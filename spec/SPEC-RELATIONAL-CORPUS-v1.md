# Relational corpus profile v1

The optional `relational` feature runs typed projection and filtering over
one Arrow IPC table from an authorized filesystem corpus snapshot. The
profile uses DataFusion 55.2.0 and exposes an async Rust entry point.

## Host setup

Build with `cargo build --locked --no-default-features --features relational`.
Use `relational::profile()` to inspect the build's backend and limits. A build
without the feature returns `TableQueryError::Unavailable`.

Publish a table through `FileCorpus::publish_source` with
`Representation::Table` and the schema ID `compute-offload.arrow-ipc-file.v1`.
Include the source in an immutable snapshot. The host issues a
`CorpusAccess` grant for its run and scope, then passes the grant alongside
its handle when executing the query.

```rust
use compute_offload::contracts::ContractVersion;
use compute_offload::relational::{query_table, TableQuery};

let request = TableQuery {
    version: ContractVersion::V1,
    source: table_source,
    project: vec!["city".to_owned().try_into()?],
    predicates: vec![],
};
let result = query_table(&corpus, &access, &run, access.handle(), &request).await?;
```

Call the query in a Tokio runtime. The source must use its whole-source
locator and match the immutable revision in the granted snapshot. Admission
checks the grant, run, scope, snapshot, and source metadata before reading
the table bytes. This entry point uses the host's live in-process
`CorpusAccess`. MCP integration requires a host-issued grant resolver.

## Query and values

The request names a nonempty projection and up to eight conjunctive
predicates over columns in the admitted table. Projected column names
are unique, case-sensitive identifiers. Column values follow the
projection order. Predicates can refer to columns outside the projection.

`TablePredicate::Compare` accepts typed equality, inequality and range
conditions. Comparison values must match the column type. Boolean
comparison supports equality and inequality. Use `IsNull` and `IsNotNull`
for null checks. A null operand satisfies neither equality nor inequality
against a non-null comparison value.

| Arrow type | Value representation |
| --- | --- |
| Boolean | `TableValue::Boolean` with a Boolean value |
| Int64 | `TableValue::Int64` with an exact signed decimal string |
| UInt64 | `TableValue::UInt64` with an exact unsigned decimal string |
| Utf8 | `TableValue::Utf8` with a string |
| Decimal128 | `TableValue::Decimal128` with the exact signed integer coefficient |

Decimal values use the Arrow column's declared precision and scale.
A coefficient of `12345` at scale 2 represents 123.45. `TableValue::Null`
represents explicit null. False, zero, empty text, decimal scale and integers
beyond JavaScript's exact-number range retain their typed representations.

The engine receives only the admitted in-memory table. The request consists
of typed identifiers, operators and literals, and DataFusion evaluates
them within that relation.

## Result and limits

A `TableResult` includes the scoped input handle, whole-source reference,
source lineage declared by the corpus metadata, backend identity, input
row count, projected columns and matched rows. Each matched row carries
its original zero-based source ordinal across all record batches. The
result lists rows by ascending source ordinal. The digest receipt binds
the request and result to the admitted snapshot and backend version.

| Limit | Maximum |
| --- | ---: |
| Encoded Arrow IPC file | 1 MiB, subject to the host grant |
| Encoded result JSON | 1 MiB |
| Input rows | 4,096 |
| Input columns | 32 |
| Record batches | 64 |
| Conjunctive predicates | 8 |

The profile accepts plain uncompressed Arrow IPC files with the listed types.
Dictionary arrays and compressed batches require another profile. Invalid
grants, unsupported schemas, malformed Arrow input and bound violations
produce typed errors. Over-limit results fail as a whole.

This profile covers the scoped, bounded scalar Arrow portion of T32. Remote
transfer, lazy workload-scale scans, large-result handles, joins, grouping,
and Substrait extension negotiation remain open.

The [implementation record](../docs/plans/relational-corpus/RECORD.md) tracks
verification and the remaining gates.
