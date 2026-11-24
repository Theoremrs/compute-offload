//! Optional, bounded DataFusion queries over an authorized Arrow IPC corpus table.
//!
//! The public contract uses portable request and result types. The host retains
//! the corpus grant and authorizes the table before the engine sees its bytes.

#[cfg(feature = "relational")]
mod engine;

#[cfg(not(feature = "relational"))]
mod engine {
    use super::{Materialized, TableQuery, TableQueryError};

    pub(super) async fn execute(
        _bytes: Vec<u8>,
        _query: &TableQuery,
    ) -> Result<Materialized, TableQueryError> {
        Err(TableQueryError::Unavailable)
    }
}

use std::collections::BTreeSet;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::contracts::{
    BackendId, BackendRef, ContractVersion, OperatorName, RelationHandle, RevisionId, RunId,
    SchemaId, SourceLocator, SourceRef, MAX_CONTROL_BYTES,
};
use crate::corpus::{CorpusAccess, CorpusError, FileCorpus, Representation, SourceMetadata};
use crate::graph::stable_hash;

const TABLE_SCHEMA: &str = "compute-offload.arrow-ipc-file.v1";
const DATAFUSION_VERSION: &str = "55.2.0";
const MAX_INPUT_ROWS: usize = 4_096;
const MAX_COLUMNS: usize = 32;
const MAX_BATCHES: usize = 64;
const MAX_PREDICATES: usize = 8;
const MAX_TEXT_LITERAL_BYTES: usize = 4_096;
const MAX_NUMERIC_LITERAL_BYTES: usize = 40;

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TableProfile {
    pub version: ContractVersion,
    pub backend: BackendRef,
    pub input_schema: SchemaId,
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub max_input_rows: usize,
    pub max_columns: usize,
    pub max_batches: usize,
    pub max_predicates: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TableQuery {
    pub version: ContractVersion,
    pub source: SourceRef,
    pub project: Vec<OperatorName>,
    #[serde(default)]
    pub predicates: Vec<TablePredicate>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum TablePredicate {
    Compare {
        column: OperatorName,
        comparison: Comparison,
        value: TableValue,
    },
    IsNull {
        column: OperatorName,
    },
    IsNotNull {
        column: OperatorName,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Use explicit null and exact base-10 strings for integers and decimals.
/// Decimal128 carries the unscaled coefficient, with scale in the column type.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum TableValue {
    Null,
    Boolean(bool),
    Int64(String),
    #[serde(rename = "uint64")]
    UInt64(String),
    Utf8(String),
    Decimal128(String),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ColumnType {
    Boolean,
    Int64,
    #[serde(rename = "uint64")]
    UInt64,
    Utf8,
    Decimal128 {
        precision: u8,
        scale: i8,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TableColumn {
    pub name: OperatorName,
    pub data_type: ColumnType,
    pub nullable: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TableRow {
    /// Zero-based ordinal across batches in the admitted source revision.
    pub source_row: u64,
    pub values: Vec<TableValue>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TableResult {
    pub version: ContractVersion,
    pub backend: BackendRef,
    pub source: SourceRef,
    pub source_lineage: Vec<SourceRef>,
    pub input: RelationHandle,
    pub columns: Vec<TableColumn>,
    pub rows: Vec<TableRow>,
    pub input_rows: usize,
    /// Digest binding the query, scoped source, backend and output.
    pub receipt: RevisionId,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "error", content = "detail", rename_all = "snake_case")]
pub enum TableQueryError {
    Unavailable,
    InvalidRequest { reason: String },
    UnsupportedSchema { reason: String },
    InvalidArrow,
    LimitExceeded { axis: String, maximum: u64 },
    Backend { reason: String },
    InvalidWorkerResult,
    Corpus(CorpusError),
}

impl fmt::Display for TableQueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("the relational profile is unavailable"),
            Self::InvalidRequest { reason } => write!(f, "invalid table query: {reason}"),
            Self::UnsupportedSchema { reason } => write!(f, "unsupported table schema: {reason}"),
            Self::InvalidArrow => f.write_str("invalid or unsupported Arrow IPC file"),
            Self::LimitExceeded { axis, maximum } => write!(f, "table {axis} exceeds {maximum}"),
            Self::Backend { reason } => write!(f, "DataFusion query failed: {reason}"),
            Self::InvalidWorkerResult => f.write_str("the engine returned an invalid table result"),
            Self::Corpus(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for TableQueryError {}

impl From<CorpusError> for TableQueryError {
    fn from(error: CorpusError) -> Self {
        Self::Corpus(error)
    }
}

struct Materialized {
    columns: Vec<TableColumn>,
    rows: Vec<TableRow>,
    input_rows: usize,
}

/// Discover the installed table profile and its materialization bounds.
pub fn profile() -> Result<TableProfile, TableQueryError> {
    if !cfg!(feature = "relational") {
        return Err(TableQueryError::Unavailable);
    }
    Ok(TableProfile {
        version: ContractVersion::V1,
        backend: BackendRef {
            id: BackendId::new("datafusion").expect("valid backend id"),
            version: RevisionId::new(DATAFUSION_VERSION).expect("valid backend version"),
        },
        input_schema: SchemaId::new(TABLE_SCHEMA).expect("valid table schema id"),
        max_input_bytes: MAX_CONTROL_BYTES,
        max_output_bytes: MAX_CONTROL_BYTES,
        max_input_rows: MAX_INPUT_ROWS,
        max_columns: MAX_COLUMNS,
        max_batches: MAX_BATCHES,
        max_predicates: MAX_PREDICATES,
    })
}

/// Apply a projection and conjunctive predicates to one authorized corpus table.
/// Call within a Tokio runtime when the relational profile is installed.
pub async fn query_table(
    corpus: &FileCorpus,
    access: &CorpusAccess,
    run: &RunId,
    input: &RelationHandle,
    query: &TableQuery,
) -> Result<TableResult, TableQueryError> {
    let installed = profile()?;
    query.validate()?;
    let metadata = corpus.inspect_source(access, run, input, &query.source)?;
    check_table(metadata, &installed)?;
    #[cfg(feature = "relational")]
    tokio::runtime::Handle::try_current().map_err(|_| TableQueryError::Backend {
        reason: "the profile requires a Tokio runtime".into(),
    })?;
    let table = corpus.read(access, run, input, &query.source)?;
    let materialized = engine::execute(table.bytes, query).await?;
    let metadata = corpus.inspect_source(access, run, input, &query.source)?;
    seal_result(input, query, installed, metadata, materialized)
}

fn check_table(metadata: &SourceMetadata, profile: &TableProfile) -> Result<(), TableQueryError> {
    if metadata.representation != Representation::Table || metadata.schema != profile.input_schema {
        return Err(TableQueryError::UnsupportedSchema {
            reason: "the source must be a published Arrow IPC corpus table".into(),
        });
    }
    check_limit("input_bytes", metadata.byte_len, profile.max_input_bytes)
}

fn seal_result(
    input: &RelationHandle,
    query: &TableQuery,
    profile: TableProfile,
    metadata: &SourceMetadata,
    table: Materialized,
) -> Result<TableResult, TableQueryError> {
    let receipt = stable_hash((
        &profile.backend,
        input,
        query,
        &metadata.sources,
        &table.columns,
        &table.rows,
        table.input_rows,
    ));
    let result = TableResult {
        version: query.version.clone(),
        backend: profile.backend,
        source: metadata.source.clone(),
        source_lineage: metadata.sources.clone(),
        input: input.clone(),
        columns: table.columns,
        rows: table.rows,
        input_rows: table.input_rows,
        receipt: RevisionId::new(receipt).expect("valid receipt digest"),
    };
    let output_bytes = serde_json::to_vec(&result)
        .map_err(|_| TableQueryError::InvalidWorkerResult)?
        .len() as u64;
    check_limit("output_bytes", output_bytes, profile.max_output_bytes)?;
    Ok(result)
}

impl TableQuery {
    fn validate(&self) -> Result<(), TableQueryError> {
        if self.source.locator != SourceLocator::Whole {
            return Err(invalid_request(
                "query input must name a whole table revision",
            ));
        }
        if self.project.is_empty() || self.project.len() > MAX_COLUMNS {
            return Err(invalid_request("projection requires 1 to 32 columns"));
        }
        let columns: BTreeSet<_> = self.project.iter().collect();
        if columns.len() != self.project.len() {
            return Err(invalid_request("projection column names must be unique"));
        }
        if self.predicates.len() > MAX_PREDICATES {
            return Err(invalid_request("at most eight predicates are supported"));
        }
        self.predicates
            .iter()
            .try_for_each(TablePredicate::validate)
    }
}

impl TablePredicate {
    fn validate(&self) -> Result<(), TableQueryError> {
        let Self::Compare {
            value, comparison, ..
        } = self
        else {
            return Ok(());
        };
        match value {
            TableValue::Null => Err(invalid_request("use a null predicate for explicit nulls")),
            TableValue::Boolean(_) if !matches!(comparison, Comparison::Eq | Comparison::Ne) => {
                Err(invalid_request("boolean comparisons support equality only"))
            }
            TableValue::Utf8(text) if text.len() > MAX_TEXT_LITERAL_BYTES => {
                Err(invalid_request("the text literal exceeds 4096 bytes"))
            }
            TableValue::Int64(text) | TableValue::UInt64(text) | TableValue::Decimal128(text)
                if text.len() > MAX_NUMERIC_LITERAL_BYTES =>
            {
                Err(invalid_request("the numeric literal exceeds 40 bytes"))
            }
            _ => Ok(()),
        }
    }
}

fn check_limit(axis: &str, actual: u64, limit: usize) -> Result<(), TableQueryError> {
    if actual > limit as u64 {
        return Err(TableQueryError::LimitExceeded {
            axis: axis.into(),
            maximum: limit as u64,
        });
    }
    Ok(())
}

fn invalid_request(reason: &str) -> TableQueryError {
    TableQueryError::InvalidRequest {
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_query_error_reads_as_its_fixed_message() {
        let reason = || "why".to_string();
        let cases = [
            (
                TableQueryError::Unavailable,
                "the relational profile is unavailable",
            ),
            (
                TableQueryError::InvalidRequest { reason: reason() },
                "invalid table query: why",
            ),
            (
                TableQueryError::UnsupportedSchema { reason: reason() },
                "unsupported table schema: why",
            ),
            (
                TableQueryError::InvalidArrow,
                "invalid or unsupported Arrow IPC file",
            ),
            (
                TableQueryError::LimitExceeded {
                    axis: "input_rows".into(),
                    maximum: 4096,
                },
                "table input_rows exceeds 4096",
            ),
            (
                TableQueryError::Backend { reason: reason() },
                "DataFusion query failed: why",
            ),
            (
                TableQueryError::InvalidWorkerResult,
                "the engine returned an invalid table result",
            ),
            (
                TableQueryError::from(CorpusError::Expired),
                "corpus grant expired",
            ),
        ];
        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
            assert!(std::error::Error::source(&error).is_none());
        }
    }
}
