#[cfg(not(feature = "relational"))]
#[test]
fn reports_an_unavailable_profile_in_exact_only_builds() {
    use compute_offload::relational::{profile, TableQueryError};

    assert!(matches!(profile(), Err(TableQueryError::Unavailable)));
}

#[cfg(feature = "relational")]
mod installed {
    use std::sync::Arc;
    use std::time::SystemTime;

    use compute_offload::contracts::{
        ContractVersion, OperatorName, RelationHandle, RevisionId, RunId, SchemaId, ScopeId,
        SourceId, SourceLocator, SourceRef,
    };
    use compute_offload::corpus::{
        CorpusAccess, CorpusError, CorpusLimits, FileCorpus, PublishSource, Representation,
    };
    use compute_offload::relational::{
        profile, query_table, ColumnType, Comparison, TableColumn, TablePredicate, TableQuery,
        TableQueryError, TableResult, TableRow, TableValue,
    };
    use datafusion::arrow::array::{
        BooleanArray, Decimal128Array, Float64Array, Int64Array, RecordBatch, StringArray,
        UInt64Array,
    };
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::arrow::ipc::writer::FileWriter;

    const TABLE_SCHEMA: &str = "compute-offload.arrow-ipc-file.v1";
    const FIRST_EXACT: i64 = 9_007_199_254_740_993;
    const COEFFICIENT: i128 = 123_450_012_345_001_234;

    fn name(value: &str) -> OperatorName {
        OperatorName::new(value).unwrap()
    }

    fn arrow_file(schema: &Schema, batches: &[RecordBatch]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = FileWriter::try_new(&mut bytes, schema).unwrap();
        for batch in batches {
            writer.write(batch).unwrap();
        }
        writer.finish().unwrap();
        drop(writer);
        bytes
    }

    fn exact_table() -> Vec<u8> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("signed", DataType::Int64, false),
            Field::new("enabled", DataType::Boolean, true),
            Field::new("Label.One", DataType::Utf8, true),
            Field::new("amount", DataType::Decimal128(20, 3), false),
            Field::new("unsigned", DataType::UInt64, false),
        ]));
        let batch = |signed, enabled, label, amount, unsigned| {
            RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(Int64Array::from(signed)),
                    Arc::new(BooleanArray::from(enabled)),
                    Arc::new(StringArray::from(label)),
                    Arc::new(
                        Decimal128Array::from(amount)
                            .with_precision_and_scale(20, 3)
                            .unwrap(),
                    ),
                    Arc::new(UInt64Array::from(unsigned)),
                ],
            )
            .unwrap()
        };
        let first = batch(
            vec![FIRST_EXACT, FIRST_EXACT - 1, FIRST_EXACT],
            vec![Some(false), Some(false), Some(true)],
            vec![
                Some("札幌"),
                Some("below integer threshold"),
                Some("filtered"),
            ],
            vec![COEFFICIENT; 3],
            vec![u64::MAX, 7, 8],
        );
        let second = batch(
            vec![i64::MAX; 3],
            vec![Some(false), None, Some(false)],
            vec![
                None,
                Some("missing condition"),
                Some("below decimal threshold"),
            ],
            vec![COEFFICIENT, COEFFICIENT, COEFFICIENT - 1],
            vec![0, 9, 10],
        );
        arrow_file(&schema, &[first, second])
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        corpus: FileCorpus,
        access: CorpusAccess,
        run: RunId,
        source: SourceRef,
        lineage: SourceRef,
    }

    impl Fixture {
        fn table(bytes: &[u8]) -> Self {
            Self::publish(bytes, Representation::Table, TABLE_SCHEMA)
        }

        fn publish(bytes: &[u8], representation: Representation, schema: &str) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let corpus = FileCorpus::open(directory.path()).unwrap();
            let origin = corpus
                .publish_source(
                    PublishSource {
                        id: SourceId::new("register").unwrap(),
                        schema: SchemaId::new("register.v1").unwrap(),
                        representation: Representation::Text,
                        extraction_version: RevisionId::new("register-text-v1").unwrap(),
                        segmentation_version: RevisionId::new("records-v1").unwrap(),
                        sources: vec![],
                    },
                    b"supporting row observations".as_slice(),
                )
                .unwrap();
            let lineage = SourceRef {
                locator: SourceLocator::Bytes { start: 0, end: 14 },
                ..origin.clone()
            };
            let source = corpus
                .publish_source(
                    PublishSource {
                        id: SourceId::new("observations").unwrap(),
                        schema: SchemaId::new(schema).unwrap(),
                        representation,
                        extraction_version: RevisionId::new("extraction-v1").unwrap(),
                        segmentation_version: RevisionId::new("segmentation-v1").unwrap(),
                        sources: vec![lineage.clone()],
                    },
                    bytes,
                )
                .unwrap();
            let snapshot = corpus.publish_snapshot(&[source.clone(), origin]).unwrap();
            let run = RunId::new("analysis-run").unwrap();
            let access = corpus
                .grant(
                    run.clone(),
                    ScopeId::new("study").unwrap(),
                    snapshot,
                    CorpusLimits::default(),
                )
                .unwrap();
            Self {
                _directory: directory,
                corpus,
                access,
                run,
                source,
                lineage,
            }
        }

        fn query(&self, project: &[&str]) -> TableQuery {
            TableQuery {
                version: ContractVersion::V1,
                source: self.source.clone(),
                project: project.iter().map(|column| name(column)).collect(),
                predicates: vec![],
            }
        }

        fn execute(&self, query: &TableQuery) -> Result<TableResult, TableQueryError> {
            self.execute_with(&self.access, &self.run, self.access.handle(), query)
        }

        fn execute_with(
            &self,
            access: &CorpusAccess,
            run: &RunId,
            input: &RelationHandle,
            query: &TableQuery,
        ) -> Result<TableResult, TableQueryError> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(query_table(&self.corpus, access, run, input, query))
        }
    }

    fn compare(column: &str, comparison: Comparison, value: TableValue) -> TablePredicate {
        TablePredicate::Compare {
            column: name(column),
            comparison,
            value,
        }
    }

    #[test]
    fn queries_scoped_arrow_batches_with_exact_values_and_source_ordinals() {
        let fixture = Fixture::table(&exact_table());
        assert!(profile().is_ok());

        let mut query = fixture.query(&["Label.One", "amount", "unsigned", "signed", "enabled"]);
        query.predicates = vec![
            compare(
                "signed",
                Comparison::Ge,
                TableValue::Int64(FIRST_EXACT.to_string()),
            ),
            compare("enabled", Comparison::Eq, TableValue::Boolean(false)),
            compare(
                "amount",
                Comparison::Ge,
                TableValue::Decimal128(COEFFICIENT.to_string()),
            ),
        ];

        let result = fixture.execute(&query).unwrap();
        assert_eq!(result.version, ContractVersion::V1);
        assert_eq!(result.source, fixture.source);
        assert_eq!(result.input, *fixture.access.handle());
        assert_eq!(
            result.source_lineage,
            std::slice::from_ref(&fixture.lineage)
        );
        let original = fixture
            .corpus
            .read(
                &fixture.access,
                &fixture.run,
                &result.input,
                &result.source_lineage[0],
            )
            .unwrap();
        assert_eq!(original.bytes, b"supporting row");
        assert_eq!(result.input_rows, 6);
        assert_eq!(
            result.columns,
            vec![
                TableColumn {
                    name: name("Label.One"),
                    data_type: ColumnType::Utf8,
                    nullable: true
                },
                TableColumn {
                    name: name("amount"),
                    data_type: ColumnType::Decimal128 {
                        precision: 20,
                        scale: 3
                    },
                    nullable: false
                },
                TableColumn {
                    name: name("unsigned"),
                    data_type: ColumnType::UInt64,
                    nullable: false
                },
                TableColumn {
                    name: name("signed"),
                    data_type: ColumnType::Int64,
                    nullable: false
                },
                TableColumn {
                    name: name("enabled"),
                    data_type: ColumnType::Boolean,
                    nullable: true
                },
            ]
        );
        assert_eq!(
            result.rows,
            vec![
                TableRow {
                    source_row: 0,
                    values: vec![
                        TableValue::Utf8("札幌".into()),
                        TableValue::Decimal128(COEFFICIENT.to_string()),
                        TableValue::UInt64(u64::MAX.to_string()),
                        TableValue::Int64(FIRST_EXACT.to_string()),
                        TableValue::Boolean(false),
                    ],
                },
                TableRow {
                    source_row: 3,
                    values: vec![
                        TableValue::Null,
                        TableValue::Decimal128(COEFFICIENT.to_string()),
                        TableValue::UInt64("0".into()),
                        TableValue::Int64(i64::MAX.to_string()),
                        TableValue::Boolean(false),
                    ],
                },
            ]
        );
        assert_eq!(fixture.execute(&query).unwrap().receipt, result.receipt);

        query.predicates.push(TablePredicate::IsNull {
            column: name("Label.One"),
        });
        let narrowed = fixture.execute(&query).unwrap();
        assert_eq!(narrowed.rows, result.rows[1..]);
        assert_ne!(narrowed.receipt, result.receipt);
    }

    #[test]
    fn supports_null_filters_on_unprojected_columns_and_retains_empty_schemas() {
        let fixture = Fixture::table(&exact_table());
        let mut query = fixture.query(&["Label.One"]);
        query.predicates = vec![
            TablePredicate::IsNull {
                column: name("enabled"),
            },
            TablePredicate::IsNotNull {
                column: name("Label.One"),
            },
        ];
        let matched = fixture.execute(&query).unwrap();
        assert_eq!(
            matched.rows,
            [TableRow {
                source_row: 4,
                values: vec![TableValue::Utf8("missing condition".into())]
            }]
        );
        query.predicates.push(compare(
            "unsigned",
            Comparison::Eq,
            TableValue::UInt64(u64::MAX.to_string()),
        ));
        let empty = fixture.execute(&query).unwrap();
        assert!(empty.rows.is_empty());
        assert_eq!(empty.input_rows, 6);
        assert_eq!(empty.columns, matched.columns);
    }

    #[test]
    fn refuses_wrong_run_scope_handle_snapshot_and_source() {
        let fixture = Fixture::table(&exact_table());
        let access = &fixture.access;
        let input = access.handle();
        let query = fixture.query(&["signed"]);

        let other_run = RunId::new("another-run").unwrap();
        assert!(matches!(
            fixture.execute_with(access, &other_run, input, &query),
            Err(TableQueryError::Corpus(CorpusError::ScopeDenied))
        ));

        let mut forged = input.clone();
        forged.scope = ScopeId::new("another-scope").unwrap();
        assert!(matches!(
            fixture.execute_with(access, &fixture.run, &forged, &query),
            Err(TableQueryError::Corpus(CorpusError::ScopeDenied))
        ));

        let mut stale = input.clone();
        stale.snapshot = RevisionId::new("another-snapshot").unwrap();
        assert!(matches!(
            fixture.execute_with(access, &fixture.run, &stale, &query),
            Err(TableQueryError::Corpus(CorpusError::StaleSnapshot))
        ));

        let expired = access.clone().expiring_at(SystemTime::UNIX_EPOCH);
        assert!(matches!(
            fixture.execute_with(&expired, &fixture.run, input, &query),
            Err(TableQueryError::Corpus(CorpusError::Expired))
        ));

        let mut unknown_source = query;
        unknown_source.source.revision = RevisionId::new("another-revision").unwrap();
        assert!(matches!(
            fixture.execute(&unknown_source),
            Err(TableQueryError::Corpus(CorpusError::UnknownSource))
        ));
    }

    #[test]
    fn applies_the_corpus_byte_grant_and_refuses_partial_sources() {
        let fixture = Fixture::table(&exact_table());
        let input = fixture.access.handle();
        let low_transfer = fixture
            .corpus
            .grant(
                fixture.run.clone(),
                input.scope.clone(),
                input.snapshot.clone(),
                CorpusLimits {
                    max_bytes: 1,
                    ..CorpusLimits::default()
                },
            )
            .unwrap();
        let mut query = fixture.query(&["signed"]);
        assert!(matches!(
            fixture.execute_with(&low_transfer, &fixture.run, low_transfer.handle(), &query),
            Err(TableQueryError::Corpus(CorpusError::LimitExceeded { .. }))
        ));

        query.source.locator = SourceLocator::Bytes { start: 0, end: 1 };
        assert!(matches!(
            fixture.execute(&query),
            Err(TableQueryError::InvalidRequest { .. })
                | Err(TableQueryError::Corpus(CorpusError::UnsupportedLocator))
        ));
    }

    #[test]
    fn rejects_unadmitted_table_metadata_and_invalid_arrow() {
        let wrong_metadata = [
            (Representation::Text, TABLE_SCHEMA),
            (Representation::Table, "unadmitted-table-schema"),
        ];
        for (representation, schema) in wrong_metadata {
            let fixture = Fixture::publish(b"not Arrow", representation, schema);
            assert!(matches!(
                fixture.execute(&fixture.query(&["signed"])),
                Err(TableQueryError::InvalidRequest { .. })
                    | Err(TableQueryError::UnsupportedSchema { .. })
            ));
        }

        let broken = Fixture::table(b"not Arrow");
        assert!(matches!(
            broken.execute(&broken.query(&["signed"])),
            Err(TableQueryError::InvalidArrow)
        ));

        let mut truncated = exact_table();
        truncated.truncate(truncated.len() - 3);
        let broken = Fixture::table(&truncated);
        assert!(matches!(
            broken.execute(&broken.query(&["signed"])),
            Err(TableQueryError::InvalidArrow)
        ));
    }

    #[test]
    fn rejects_unavailable_fields_coercion_and_out_of_range_literals() {
        let fixture = Fixture::table(&exact_table());
        assert!(matches!(
            fixture.execute(&fixture.query(&["unknown"])),
            Err(TableQueryError::InvalidRequest { .. })
        ));
        assert!(matches!(
            fixture.execute(&fixture.query(&["signed", "signed"])),
            Err(TableQueryError::InvalidRequest { .. })
        ));

        let invalid = [
            compare("signed", Comparison::Eq, TableValue::UInt64("1".into())),
            compare(
                "signed",
                Comparison::Eq,
                TableValue::Int64("9223372036854775808".into()),
            ),
            compare(
                "amount",
                Comparison::Eq,
                TableValue::Decimal128("100000000000000000000".into()),
            ),
            compare("enabled", Comparison::Eq, TableValue::Null),
            compare("enabled", Comparison::Lt, TableValue::Boolean(true)),
        ];
        for predicate in invalid {
            let mut query = fixture.query(&["signed"]);
            query.predicates = vec![predicate];
            assert!(matches!(
                fixture.execute(&query),
                Err(TableQueryError::InvalidRequest { .. })
            ));
        }
    }

    #[test]
    fn reports_an_output_limit_when_json_expands_the_arrow_values() {
        let schema = Arc::new(Schema::new(vec![Field::new("text", DataType::Utf8, false)]));
        let values = vec!["\u{0001}".repeat(5_000); 40];
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(StringArray::from_iter_values(&values))],
        )
        .unwrap();
        let fixture = Fixture::table(&arrow_file(&schema, &[batch]));
        assert!(matches!(
            fixture.execute(&fixture.query(&["text"])),
            Err(TableQueryError::LimitExceeded { .. })
        ));
    }

    #[test]
    fn rejects_unsupported_column_types_and_bounds_input_row_count() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "scores",
            DataType::Float64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Float64Array::from(vec![1.0]))],
        )
        .unwrap();
        let unsupported = Fixture::table(&arrow_file(&schema, &[batch]));
        assert!(matches!(
            unsupported.execute(&unsupported.query(&["scores"])),
            Err(TableQueryError::UnsupportedSchema { .. })
        ));

        let schema = Arc::new(Schema::new(vec![Field::new(
            "signed",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int64Array::from(vec![0; 4097]))],
        )
        .unwrap();
        let oversized = Fixture::table(&arrow_file(&schema, &[batch]));
        assert!(matches!(
            oversized.execute(&oversized.query(&["signed"])),
            Err(TableQueryError::LimitExceeded { .. })
        ));
    }
}
