//! Admission and execution of the flat Arrow IPC relational profile.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::str::FromStr;
use std::sync::Arc;

use datafusion::arrow::array::{Array, ArrayRef, Decimal128Array, UInt64Array};
use datafusion::arrow::buffer::Buffer;
use datafusion::arrow::datatypes::{
    validate_decimal_precision_and_scale, DataType, Decimal128Type, Field, Schema, SchemaRef,
};
use datafusion::arrow::ipc::{
    self,
    reader::{read_footer_length, FileDecoder},
    Block, MetadataVersion,
};
use datafusion::arrow::record_batch::RecordBatch;
use datafusion::arrow::util::bit_util::get_bit;
use datafusion::common::{Column, ScalarValue};
use datafusion::logical_expr::Expr;
use datafusion::prelude::{lit, SessionConfig, SessionContext};

use crate::contracts::OperatorName;

use super::{
    check_limit, ColumnType, Comparison, Materialized, TableColumn, TablePredicate, TableQuery,
    TableQueryError, TableRow, TableValue, MAX_BATCHES, MAX_COLUMNS, MAX_INPUT_ROWS,
};

const SOURCE_ROW: &str = "__offload_source_row";
const IPC_HEADER_BYTES: usize = 8;
const IPC_FOOTER_TRAILER_BYTES: usize = 10;

struct Table {
    columns: Vec<TableColumn>,
    batches: Vec<RecordBatch>,
    row_count: usize,
}

pub(super) async fn execute(
    bytes: Vec<u8>,
    query: &TableQuery,
) -> Result<Materialized, TableQueryError> {
    let table = decode_table(Buffer::from(bytes))?;
    let columns = query
        .project
        .iter()
        .map(|name| lookup(&table.columns, name).cloned())
        .collect::<Result<Vec<_>, _>>()?;
    let projection: Vec<_> = columns
        .iter()
        .map(|column| column_expr(column.name.as_str()))
        .chain(std::iter::once(column_expr(SOURCE_ROW)))
        .collect();
    let predicates = query
        .predicates
        .iter()
        .map(|predicate| lower_predicate(&table.columns, predicate))
        .collect::<Result<Vec<_>, _>>()?;
    let batches = filter_and_project(table.batches, predicates, projection).await?;
    let rows = materialize_rows(&batches, &columns, table.row_count)?;
    Ok(Materialized {
        columns,
        rows,
        input_rows: table.row_count,
    })
}

/// Filter by the conjunction of the predicates, then project, in one partition.
async fn filter_and_project(
    batches: Vec<RecordBatch>,
    predicates: Vec<Expr>,
    projection: Vec<Expr>,
) -> Result<Vec<RecordBatch>, TableQueryError> {
    let ctx = SessionContext::new_with_config(
        SessionConfig::new()
            .with_target_partitions(1)
            .with_create_default_catalog_and_schema(false),
    );
    let mut frame = ctx.read_batches(batches).map_err(backend)?;
    if let Some(predicate) = predicates.into_iter().reduce(Expr::and) {
        frame = frame.filter(predicate).map_err(backend)?;
    }
    frame
        .select(projection)
        .map_err(backend)?
        .collect()
        .await
        .map_err(backend)
}

fn decode_table(bytes: Buffer) -> Result<Table, TableQueryError> {
    let footer_start = footer_offset(&bytes)?;
    let footer = ipc::root_as_footer(&bytes[footer_start..bytes.len() - IPC_FOOTER_TRAILER_BYTES])
        .map_err(|_| TableQueryError::InvalidArrow)?;
    let version = admitted_version(&footer)?;
    let (columns, schema) = decode_schema(footer.schema().ok_or(TableQueryError::InvalidArrow)?)?;
    let (batches, row_count) =
        decode_blocks(&bytes, footer_start, &footer, schema, version, &columns)?;
    Ok(Table {
        columns,
        batches,
        row_count,
    })
}

/// Decode every record batch in file order, numbering rows across them. A file
/// with no batches still yields one empty, numbered batch of its schema.
fn decode_blocks(
    bytes: &Buffer,
    footer_start: usize,
    footer: &ipc::Footer<'_>,
    schema: SchemaRef,
    version: MetadataVersion,
    columns: &[TableColumn],
) -> Result<(Vec<RecordBatch>, usize), TableQueryError> {
    let blocks = footer
        .recordBatches()
        .ok_or(TableQueryError::InvalidArrow)?;
    check_limit("input_batches", blocks.len() as u64, MAX_BATCHES)?;

    let decoder = FileDecoder::new(Arc::clone(&schema), version);
    let mut batches = Vec::with_capacity(blocks.len().max(1));
    let mut row_count = 0;
    let mut next_offset = IPC_HEADER_BYTES;
    for block in blocks {
        let range = block_range(block, next_offset, footer_start)?;
        next_offset = range.end;
        let data = bytes.slice_with_length(range.start, range.len());
        let (batch, rows) = decode_block(&decoder, block, &data, columns, row_count)?;
        batches.push(batch);
        row_count += rows;
    }
    if batches.is_empty() {
        batches.push(with_ordinals(RecordBatch::new_empty(schema), 0)?);
    }
    Ok((batches, row_count))
}

/// Refuse dictionary data and any metadata version other than V4 or V5.
fn admitted_version(footer: &ipc::Footer<'_>) -> Result<MetadataVersion, TableQueryError> {
    if footer
        .dictionaries()
        .is_some_and(|blocks| !blocks.is_empty())
    {
        return Err(unsupported(
            "dictionary encoded Arrow data is outside this profile",
        ));
    }
    let version = footer.version();
    if !matches!(version, MetadataVersion::V4 | MetadataVersion::V5) {
        return Err(unsupported("expected Arrow IPC metadata version V4 or V5"));
    }
    Ok(version)
}

/// Validate, decode and number one record batch whose first row is `row_count`.
fn decode_block(
    decoder: &FileDecoder,
    block: &Block,
    data: &Buffer,
    columns: &[TableColumn],
    row_count: usize,
) -> Result<(RecordBatch, usize), TableQueryError> {
    let (rows, ipc_batch) = validate_batch(data, block, columns)?;
    check_limit("input_rows", (row_count + rows) as u64, MAX_INPUT_ROWS)?;
    let batch = decoder
        .read_record_batch(block, data)
        .map_err(|_| TableQueryError::InvalidArrow)?
        .ok_or(TableQueryError::InvalidArrow)?;
    validate_decoded_batch(&batch, ipc_batch, columns, rows)?;
    Ok((with_ordinals(batch, row_count)?, rows))
}

fn footer_offset(bytes: &[u8]) -> Result<usize, TableQueryError> {
    if !bytes.starts_with(b"ARROW1") || bytes.len() < IPC_HEADER_BYTES + IPC_FOOTER_TRAILER_BYTES {
        return Err(TableQueryError::InvalidArrow);
    }
    let trailer_start = bytes.len() - IPC_FOOTER_TRAILER_BYTES;
    let tail = bytes[trailer_start..]
        .try_into()
        .map_err(|_| TableQueryError::InvalidArrow)?;
    let footer_bytes = read_footer_length(tail).map_err(|_| TableQueryError::InvalidArrow)?;
    trailer_start
        .checked_sub(footer_bytes)
        .filter(|offset| *offset >= IPC_HEADER_BYTES)
        .ok_or(TableQueryError::InvalidArrow)
}

fn decode_schema(
    schema: ipc::Schema<'_>,
) -> Result<(Vec<TableColumn>, SchemaRef), TableQueryError> {
    check_schema_header(&schema)?;
    let fields = schema.fields().ok_or(TableQueryError::InvalidArrow)?;
    check_limit("input_columns", fields.len() as u64, MAX_COLUMNS)?;
    if fields.is_empty() {
        return Err(unsupported("at least one Arrow column is required"));
    }

    let mut names = BTreeSet::new();
    let mut columns = Vec::with_capacity(fields.len());
    let mut arrow_fields = Vec::with_capacity(fields.len());
    for field in fields {
        let (column, arrow_field) = decode_field(field, &mut names)?;
        columns.push(column);
        arrow_fields.push(arrow_field);
    }
    Ok((columns, Arc::new(Schema::new(arrow_fields))))
}

/// One uniquely named, admitted column and the Arrow field it decodes as.
fn decode_field<'a>(
    field: ipc::Field<'a>,
    names: &mut BTreeSet<&'a str>,
) -> Result<(TableColumn, Field), TableQueryError> {
    let raw = field.name().ok_or(TableQueryError::InvalidArrow)?;
    let name = OperatorName::new(raw).map_err(|_| unsupported("invalid Arrow column name"))?;
    if !names.insert(raw) {
        return Err(unsupported("Arrow column names must be unique"));
    }
    let (data_type, arrow_type) = decode_column_type(field)?;
    let nullable = field.nullable();
    Ok((
        TableColumn {
            name,
            data_type,
            nullable,
        },
        Field::new(raw, arrow_type, nullable),
    ))
}

fn check_schema_header(schema: &ipc::Schema<'_>) -> Result<(), TableQueryError> {
    if !schema.endianness().equals_to_target_endianness() {
        return Err(unsupported("Arrow IPC byte order must match the worker"));
    }
    if schema
        .features()
        .is_some_and(|features| !features.is_empty())
    {
        return Err(unsupported(
            "extended Arrow IPC features are outside this profile",
        ));
    }
    Ok(())
}

fn decode_column_type(field: ipc::Field<'_>) -> Result<(ColumnType, DataType), TableQueryError> {
    check_plain_field(&field)?;
    match field.type_type() {
        ipc::Type::Bool if field.type_as_bool().is_some() => {
            Ok((ColumnType::Boolean, DataType::Boolean))
        }
        ipc::Type::Utf8 if field.type_as_utf_8().is_some() => {
            Ok((ColumnType::Utf8, DataType::Utf8))
        }
        ipc::Type::Int => decode_int(field.type_as_int().ok_or(TableQueryError::InvalidArrow)?),
        ipc::Type::Decimal => decode_decimal(
            field
                .type_as_decimal()
                .ok_or(TableQueryError::InvalidArrow)?,
        ),
        _ => Err(unsupported("unsupported Arrow column type")),
    }
}

/// Refuse nested, dictionary encoded and extension-typed columns.
fn check_plain_field(field: &ipc::Field<'_>) -> Result<(), TableQueryError> {
    if field.dictionary().is_some()
        || field
            .children()
            .is_some_and(|children| !children.is_empty())
    {
        return Err(unsupported(
            "nested or dictionary encoded Arrow columns are outside this profile",
        ));
    }
    let extension = |entry: ipc::KeyValue<'_>| {
        entry
            .key()
            .is_some_and(|key| key.starts_with("ARROW:extension:"))
    };
    if field
        .custom_metadata()
        .is_some_and(|entries| entries.iter().any(extension))
    {
        return Err(unsupported(
            "Arrow extension types are outside this profile",
        ));
    }
    Ok(())
}

fn decode_int(int: ipc::Int<'_>) -> Result<(ColumnType, DataType), TableQueryError> {
    match (int.bitWidth(), int.is_signed()) {
        (64, true) => Ok((ColumnType::Int64, DataType::Int64)),
        (64, false) => Ok((ColumnType::UInt64, DataType::UInt64)),
        _ => Err(unsupported("only 64-bit integer columns are admitted")),
    }
}

fn decode_decimal(decimal: ipc::Decimal<'_>) -> Result<(ColumnType, DataType), TableQueryError> {
    let precision = u8::try_from(decimal.precision()).map_err(|_| TableQueryError::InvalidArrow)?;
    let scale = i8::try_from(decimal.scale()).map_err(|_| TableQueryError::InvalidArrow)?;
    if decimal.bitWidth() != 128 {
        return Err(unsupported("only Decimal128 columns are admitted"));
    }
    validate_decimal_precision_and_scale::<Decimal128Type>(precision, scale)
        .map_err(|_| TableQueryError::InvalidArrow)?;
    Ok((
        ColumnType::Decimal128 { precision, scale },
        DataType::Decimal128(precision, scale),
    ))
}

fn block_range(
    block: &Block,
    minimum: usize,
    limit: usize,
) -> Result<std::ops::Range<usize>, TableQueryError> {
    let start = usize::try_from(block.offset()).map_err(|_| TableQueryError::InvalidArrow)?;
    let metadata =
        usize::try_from(block.metaDataLength()).map_err(|_| TableQueryError::InvalidArrow)?;
    let body = usize::try_from(block.bodyLength()).map_err(|_| TableQueryError::InvalidArrow)?;
    let end = start
        .checked_add(metadata)
        .and_then(|value| value.checked_add(body))
        .filter(|end| start >= minimum && *end <= limit)
        .ok_or(TableQueryError::InvalidArrow)?;
    Ok(start..end)
}

fn validate_batch<'a>(
    data: &'a Buffer,
    block: &Block,
    columns: &[TableColumn],
) -> Result<(usize, ipc::RecordBatch<'a>), TableQueryError> {
    // block_range has already proved that the lengths are nonnegative and fit.
    let (metadata, body) = data.split_at(block.metaDataLength() as usize);
    let batch = record_batch_header(metadata, body.len())?;
    let rows = usize::try_from(batch.length()).map_err(|_| TableQueryError::InvalidArrow)?;
    check_limit("input_rows", rows as u64, MAX_INPUT_ROWS)?;
    check_nodes(batch, columns)?;
    validate_buffers(batch, body, columns, rows)?;
    Ok((rows, batch))
}

/// The record batch header of a message whose body is `body_len` bytes, refusing
/// compressed or variadic buffers.
fn record_batch_header(
    metadata: &[u8],
    body_len: usize,
) -> Result<ipc::RecordBatch<'_>, TableQueryError> {
    let message = read_message(metadata)?;
    if usize::try_from(message.bodyLength()).ok() != Some(body_len) {
        return Err(TableQueryError::InvalidArrow);
    }
    let batch = message
        .header_as_record_batch()
        .ok_or(TableQueryError::InvalidArrow)?;
    if batch.compression().is_some()
        || batch
            .variadicBufferCounts()
            .is_some_and(|counts| !counts.is_empty())
    {
        return Err(unsupported(
            "compressed or variadic Arrow buffers are outside this profile",
        ));
    }
    Ok(batch)
}

/// One field node per column, each spanning the batch, with an admissible null
/// count and no nulls in a non-nullable column.
fn check_nodes(
    batch: ipc::RecordBatch<'_>,
    columns: &[TableColumn],
) -> Result<(), TableQueryError> {
    let nodes = batch.nodes().ok_or(TableQueryError::InvalidArrow)?;
    let admissible = |node: &ipc::FieldNode, column: &TableColumn| {
        node.length() == batch.length()
            && (0..=batch.length()).contains(&node.null_count())
            && (column.nullable || node.null_count() == 0)
    };
    if nodes.len() != columns.len()
        || !nodes
            .iter()
            .zip(columns)
            .all(|(node, column)| admissible(node, column))
    {
        return Err(TableQueryError::InvalidArrow);
    }
    Ok(())
}

fn read_message(metadata: &[u8]) -> Result<ipc::Message<'_>, TableQueryError> {
    let frame = metadata.strip_prefix(&[0xff; 4]).unwrap_or(metadata);
    let (length, payload) = frame
        .split_first_chunk::<4>()
        .ok_or(TableQueryError::InvalidArrow)?;
    if usize::try_from(i32::from_le_bytes(*length)).ok() != Some(payload.len()) {
        return Err(TableQueryError::InvalidArrow);
    }
    ipc::root_as_message(payload).map_err(|_| TableQueryError::InvalidArrow)
}

fn validate_buffers(
    batch: ipc::RecordBatch<'_>,
    body: &[u8],
    columns: &[TableColumn],
    rows: usize,
) -> Result<(), TableQueryError> {
    let mut buffers = batch.buffers().ok_or(TableQueryError::InvalidArrow)?.iter();
    let nodes = batch.nodes().ok_or(TableQueryError::InvalidArrow)?;
    let mut minimum = 0;
    for (column, node) in columns.iter().zip(nodes) {
        let validity = advance_buffer(buffers.next(), &mut minimum, body.len())?;
        validate_bitmap(&body[validity], rows, node.null_count() as usize)?;
        for _ in 0..value_buffer_count(column.data_type) {
            advance_buffer(buffers.next(), &mut minimum, body.len())?;
        }
    }
    if buffers.next().is_some() {
        return Err(TableQueryError::InvalidArrow);
    }
    Ok(())
}

/// Utf8 carries offsets and values; every other admitted type one value buffer.
fn value_buffer_count(data_type: ColumnType) -> usize {
    if matches!(data_type, ColumnType::Utf8) {
        2
    } else {
        1
    }
}

fn advance_buffer(
    buffer: Option<&ipc::Buffer>,
    minimum: &mut usize,
    body_len: usize,
) -> Result<std::ops::Range<usize>, TableQueryError> {
    let buffer = buffer.ok_or(TableQueryError::InvalidArrow)?;
    let offset = usize::try_from(buffer.offset()).map_err(|_| TableQueryError::InvalidArrow)?;
    let length = usize::try_from(buffer.length()).map_err(|_| TableQueryError::InvalidArrow)?;
    let end = offset
        .checked_add(length)
        .filter(|end| offset >= *minimum && *end <= body_len)
        .ok_or(TableQueryError::InvalidArrow)?;
    *minimum = end;
    Ok(offset..end)
}

// FileDecoder omits the bitmap when a node declares zero nulls. Verify the
// actual row bits here so an inconsistent declaration cannot hide null data.
fn validate_bitmap(
    bytes: &[u8],
    rows: usize,
    expected_nulls: usize,
) -> Result<(), TableQueryError> {
    if bytes.is_empty() && expected_nulls == 0 {
        return Ok(());
    }
    if bytes.len() < rows.div_ceil(8)
        || (0..rows).filter(|&row| !get_bit(bytes, row)).count() != expected_nulls
    {
        return Err(TableQueryError::InvalidArrow);
    }
    Ok(())
}

fn validate_decoded_batch(
    batch: &RecordBatch,
    ipc_batch: ipc::RecordBatch<'_>,
    columns: &[TableColumn],
    rows: usize,
) -> Result<(), TableQueryError> {
    if batch.num_rows() != rows {
        return Err(TableQueryError::InvalidArrow);
    }
    let nodes = ipc_batch.nodes().ok_or(TableQueryError::InvalidArrow)?;
    for ((column, array), node) in columns.iter().zip(batch.columns()).zip(nodes) {
        if usize::try_from(node.null_count()).ok() != Some(array.null_count()) {
            return Err(TableQueryError::InvalidArrow);
        }
        if let ColumnType::Decimal128 { precision, .. } = column.data_type {
            array
                .as_any()
                .downcast_ref::<Decimal128Array>()
                .ok_or(TableQueryError::InvalidArrow)?
                .validate_decimal_precision(precision)
                .map_err(|_| TableQueryError::InvalidArrow)?;
        }
    }
    Ok(())
}

fn with_ordinals(batch: RecordBatch, start: usize) -> Result<RecordBatch, TableQueryError> {
    let mut fields = batch.schema().fields().iter().cloned().collect::<Vec<_>>();
    fields.push(Arc::new(Field::new(SOURCE_ROW, DataType::UInt64, false)));
    let mut arrays = batch.columns().to_vec();
    let range = start as u64..(start + batch.num_rows()) as u64;
    arrays.push(Arc::new(UInt64Array::from_iter_values(range)));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
        .map_err(|_| TableQueryError::InvalidArrow)
}

fn column_expr(name: &str) -> Expr {
    Expr::Column(Column::from_name(name))
}

fn lookup<'a>(
    columns: &'a [TableColumn],
    name: &OperatorName,
) -> Result<&'a TableColumn, TableQueryError> {
    columns
        .iter()
        .find(|column| column.name == *name)
        .ok_or_else(|| invalid("query refers to an unknown column"))
}

fn lower_predicate(
    columns: &[TableColumn],
    predicate: &TablePredicate,
) -> Result<Expr, TableQueryError> {
    let name = match predicate {
        TablePredicate::Compare { column, .. }
        | TablePredicate::IsNull { column }
        | TablePredicate::IsNotNull { column } => column,
    };
    let column = lookup(columns, name)?;
    let left = column_expr(name.as_str());
    match predicate {
        TablePredicate::IsNull { .. } => Ok(left.is_null()),
        TablePredicate::IsNotNull { .. } => Ok(left.is_not_null()),
        TablePredicate::Compare {
            comparison, value, ..
        } => {
            let right = lit(typed_literal(&column.data_type, value)?);
            Ok(compare(left, *comparison, right))
        }
    }
}

fn compare(left: Expr, comparison: Comparison, right: Expr) -> Expr {
    match comparison {
        Comparison::Eq => left.eq(right),
        Comparison::Ne => left.not_eq(right),
        Comparison::Lt => left.lt(right),
        Comparison::Le => left.lt_eq(right),
        Comparison::Gt => left.gt(right),
        Comparison::Ge => left.gt_eq(right),
    }
}

fn typed_literal(column: &ColumnType, value: &TableValue) -> Result<ScalarValue, TableQueryError> {
    match (column, value) {
        (ColumnType::Boolean, TableValue::Boolean(value)) => Ok(ScalarValue::Boolean(Some(*value))),
        (ColumnType::Int64, TableValue::Int64(value)) => {
            parse_numeric(value).map(|number| ScalarValue::Int64(Some(number)))
        }
        (ColumnType::UInt64, TableValue::UInt64(value)) => {
            parse_numeric(value).map(|number| ScalarValue::UInt64(Some(number)))
        }
        (ColumnType::Utf8, TableValue::Utf8(value)) => Ok(ScalarValue::Utf8(Some(value.clone()))),
        (ColumnType::Decimal128 { precision, scale }, TableValue::Decimal128(value)) => {
            decimal_literal(*precision, *scale, value)
        }
        (_, TableValue::Null) => Err(invalid("use is_null or is_not_null for a null test")),
        _ => Err(invalid(
            "predicate value must match the column type exactly",
        )),
    }
}

fn decimal_literal(precision: u8, scale: i8, value: &str) -> Result<ScalarValue, TableQueryError> {
    let value: i128 = parse_numeric(value)?;
    if value.unsigned_abs() >= 10_u128.pow(u32::from(precision)) {
        return Err(invalid("decimal coefficient exceeds the column precision"));
    }
    Ok(ScalarValue::Decimal128(Some(value), precision, scale))
}

fn parse_numeric<T: Display + FromStr>(value: &str) -> Result<T, TableQueryError> {
    let parsed = value
        .parse::<T>()
        .map_err(|_| invalid("invalid numeric predicate value"))?;
    if parsed.to_string() != value {
        return Err(invalid(
            "numeric predicate values require a canonical base-10 integer string",
        ));
    }
    Ok(parsed)
}

fn materialize_rows(
    batches: &[RecordBatch],
    projected: &[TableColumn],
    input_rows: usize,
) -> Result<Vec<TableRow>, TableQueryError> {
    let mut rows = Vec::new();
    let mut seen = BTreeSet::new();
    for batch in batches {
        let (ordinal, columns) = batch
            .columns()
            .split_last()
            .ok_or(TableQueryError::InvalidWorkerResult)?;
        let schema = batch.schema();
        let expected = projected
            .iter()
            .map(|column| column.name.as_str())
            .chain(std::iter::once(SOURCE_ROW));
        if !schema
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .eq(expected)
        {
            return Err(TableQueryError::InvalidWorkerResult);
        }
        let ordinal = ordinal
            .as_any()
            .downcast_ref::<UInt64Array>()
            .ok_or(TableQueryError::InvalidWorkerResult)?;
        for (index, source_row) in ordinal.iter().enumerate() {
            let source_row = source_row
                .filter(|row| *row < input_rows as u64 && seen.insert(*row))
                .ok_or(TableQueryError::InvalidWorkerResult)?;
            let values = columns
                .iter()
                .map(|column| read_cell(column, index))
                .collect::<Result<_, _>>()?;
            rows.push(TableRow { source_row, values });
        }
    }
    rows.sort_unstable_by_key(|row| row.source_row);
    Ok(rows)
}

fn read_cell(column: &ArrayRef, row: usize) -> Result<TableValue, TableQueryError> {
    if column.is_null(row) {
        return Ok(TableValue::Null);
    }
    let scalar = ScalarValue::try_from_array(column.as_ref(), row).map_err(backend)?;
    match scalar {
        ScalarValue::Boolean(Some(value)) => Ok(TableValue::Boolean(value)),
        ScalarValue::Int64(Some(value)) => Ok(TableValue::Int64(value.to_string())),
        ScalarValue::UInt64(Some(value)) => Ok(TableValue::UInt64(value.to_string())),
        ScalarValue::Utf8(Some(value)) => Ok(TableValue::Utf8(value)),
        ScalarValue::Decimal128(Some(value), _, _) => Ok(TableValue::Decimal128(value.to_string())),
        _ => Err(TableQueryError::InvalidWorkerResult),
    }
}

fn unsupported(reason: &str) -> TableQueryError {
    TableQueryError::UnsupportedSchema {
        reason: reason.into(),
    }
}

fn invalid(reason: &str) -> TableQueryError {
    TableQueryError::InvalidRequest {
        reason: reason.into(),
    }
}

fn backend(error: datafusion::error::DataFusionError) -> TableQueryError {
    TableQueryError::Backend {
        reason: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{column_expr, invalid, lower_predicate, typed_literal, validate_bitmap};
    use crate::contracts::OperatorName;
    use crate::relational::{ColumnType, Comparison, TableColumn, TablePredicate, TableValue};
    use datafusion::common::ScalarValue;
    use datafusion::logical_expr::Expr;
    use datafusion::prelude::lit;

    fn name(text: &str) -> OperatorName {
        OperatorName::new(text).expect("a valid column name")
    }

    #[test]
    fn every_predicate_lowers_to_its_own_expression() {
        let columns = [TableColumn {
            name: name("n"),
            data_type: ColumnType::Int64,
            nullable: true,
        }];
        let seven = || lit(ScalarValue::Int64(Some(7)));
        let n = || column_expr("n");
        let comparisons: [(Comparison, Expr); 6] = [
            (Comparison::Eq, n().eq(seven())),
            (Comparison::Ne, n().not_eq(seven())),
            (Comparison::Lt, n().lt(seven())),
            (Comparison::Le, n().lt_eq(seven())),
            (Comparison::Gt, n().gt(seven())),
            (Comparison::Ge, n().gt_eq(seven())),
        ];
        for (comparison, expected) in comparisons {
            let predicate = TablePredicate::Compare {
                column: name("n"),
                comparison,
                value: TableValue::Int64("7".into()),
            };
            assert_eq!(lower_predicate(&columns, &predicate), Ok(expected));
        }
        assert_eq!(
            lower_predicate(&columns, &TablePredicate::IsNull { column: name("n") }),
            Ok(n().is_null())
        );
        assert_eq!(
            lower_predicate(&columns, &TablePredicate::IsNotNull { column: name("n") }),
            Ok(n().is_not_null())
        );
        assert_eq!(
            lower_predicate(&columns, &TablePredicate::IsNull { column: name("m") }),
            Err(invalid("query refers to an unknown column"))
        );
    }

    #[test]
    fn a_literal_is_admitted_only_in_its_own_column_type() {
        let decimal = ColumnType::Decimal128 {
            precision: 3,
            scale: 1,
        };
        let text = |value: &str| value.to_string();
        let cases = [
            (
                ColumnType::Boolean,
                TableValue::Boolean(true),
                Ok(ScalarValue::Boolean(Some(true))),
            ),
            (
                ColumnType::Int64,
                TableValue::Int64(text("-3")),
                Ok(ScalarValue::Int64(Some(-3))),
            ),
            (
                ColumnType::UInt64,
                TableValue::UInt64(text("3")),
                Ok(ScalarValue::UInt64(Some(3))),
            ),
            (
                ColumnType::Utf8,
                TableValue::Utf8(text("x")),
                Ok(ScalarValue::Utf8(Some(text("x")))),
            ),
            (
                decimal,
                TableValue::Decimal128(text("-999")),
                Ok(ScalarValue::Decimal128(Some(-999), 3, 1)),
            ),
            (
                decimal,
                TableValue::Decimal128(text("1000")),
                Err(invalid("decimal coefficient exceeds the column precision")),
            ),
            (
                decimal,
                TableValue::Decimal128(text("-1000")),
                Err(invalid("decimal coefficient exceeds the column precision")),
            ),
            (
                ColumnType::Int64,
                TableValue::Null,
                Err(invalid("use is_null or is_not_null for a null test")),
            ),
            (
                ColumnType::Int64,
                TableValue::UInt64(text("3")),
                Err(invalid(
                    "predicate value must match the column type exactly",
                )),
            ),
            (
                ColumnType::Int64,
                TableValue::Int64(text("07")),
                Err(invalid(
                    "numeric predicate values require a canonical base-10 integer string",
                )),
            ),
            (
                ColumnType::UInt64,
                TableValue::UInt64(text("-1")),
                Err(invalid("invalid numeric predicate value")),
            ),
        ];
        for (column, value, expected) in cases {
            assert_eq!(
                typed_literal(&column, &value),
                expected,
                "{column:?} {value:?}"
            );
        }
    }

    #[test]
    fn verifies_row_validity_even_when_the_declared_null_count_is_zero() {
        assert!(validate_bitmap(&[0b0000_0101], 3, 0).is_err());
        assert!(validate_bitmap(&[0b0000_0101], 3, 1).is_ok());
        assert!(validate_bitmap(&[0b0000_0111], 3, 0).is_ok());
        assert!(validate_bitmap(&[], 3, 0).is_ok());
        assert!(validate_bitmap(&[], 3, 1).is_err());
        assert!(validate_bitmap(&[0xff], 9, 0).is_err());
    }
}
