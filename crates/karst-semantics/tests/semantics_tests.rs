use std::collections::{BTreeMap, BTreeSet};

use karst_semantics::{
    bind_query, classify_hint, classify_model_diff, extract_file_dependencies, parse_data_type,
    types_equivalent_for_target, validate_type_for_storage, BindContext, CanonicalTableRef,
    ChangeCategory, ColumnMeta, ColumnOrigin, DataType, HintClass, InMemoryCatalog,
    ModelSnapshotSummary, StorageKind, StorageTarget, TableMeta, TimestampTz, TransformKind,
};
use karst_syntax::ast::{
    DorisBuckets, DorisDistribution, DorisKeyModel, DorisKeyType, DorisStorageSpec, Expr, Hint,
    Ident, SetExpr, StorageSpec, TableRef,
};
use karst_syntax::{parse_file, parse_query, Span};

#[test]
fn validates_iceberg_and_doris_type_guards() {
    let target_v2 = StorageTarget::Iceberg { format_version: 2 };
    let target_v3 = StorageTarget::Iceberg { format_version: 3 };
    let hybrid_v2 = StorageTarget::HybridTiered {
        iceberg_format_version: 2,
    };

    assert!(!validate_type_for_storage(&DataType::LargeInt, target_v2).is_empty());
    assert!(
        validate_type_for_storage(&DataType::LargeInt, StorageTarget::DorisInternal).is_empty()
    );

    assert!(!validate_type_for_storage(
        &DataType::Decimal {
            precision: 40,
            scale: 4
        },
        target_v2
    )
    .is_empty());
    assert!(validate_type_for_storage(
        &DataType::Decimal {
            precision: 38,
            scale: 4
        },
        target_v2
    )
    .is_empty());

    assert!(!validate_type_for_storage(&DataType::Variant, target_v2).is_empty());
    assert!(validate_type_for_storage(&DataType::Variant, target_v3).is_empty());

    assert!(!validate_type_for_storage(
        &DataType::Timestamp {
            precision: 3,
            tz: TimestampTz::Ntz
        },
        target_v2
    )
    .is_empty());

    assert!(!validate_type_for_storage(&DataType::Bitmap, target_v3).is_empty());
    assert!(!validate_type_for_storage(&DataType::Hll, hybrid_v2).is_empty());
    assert!(validate_type_for_storage(&DataType::Bitmap, StorageTarget::DorisInternal).is_empty());
}

#[test]
fn iceberg_lossless_widening_prevents_false_drift() {
    let target = StorageTarget::Iceberg { format_version: 2 };
    assert!(types_equivalent_for_target(
        &DataType::TinyInt,
        &DataType::Int,
        target
    ));
    assert!(types_equivalent_for_target(
        &DataType::VarChar(255),
        &DataType::String,
        target
    ));
    assert!(!types_equivalent_for_target(
        &DataType::TinyInt,
        &DataType::Int,
        StorageTarget::DorisInternal
    ));
    assert!(types_equivalent_for_target(
        &DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Utc,
        },
        &DataType::Timestamp {
            precision: 0,
            tz: TimestampTz::Ntz,
        },
        target
    ));
    assert!(types_equivalent_for_target(
        &DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Utc,
        },
        &DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Ntz,
        },
        target
    ));
    assert!(!types_equivalent_for_target(
        &DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Utc,
        },
        &DataType::Timestamp {
            precision: 3,
            tz: TimestampTz::Ntz,
        },
        target
    ));
    assert!(!types_equivalent_for_target(
        &DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Utc,
        },
        &DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Ntz,
        },
        StorageTarget::DorisInternal
    ));
}

#[test]
fn hint_classification_defaults_unknown_set_var_to_semantic() {
    let sp = Span::default();
    assert_eq!(classify_hint(&Hint::Broadcast), HintClass::ExecutionOnly);
    assert_eq!(
        classify_hint(&Hint::Leading(vec![Ident::new("a", false, sp)])),
        HintClass::ExecutionOnly
    );
    assert_eq!(
        classify_hint(&Hint::SetVar(vec![(
            Ident::new("exec_mem_limit", false, sp),
            Expr::String("8G".to_string())
        )])),
        HintClass::ExecutionOnly
    );
    assert_eq!(
        classify_hint(&Hint::SetVar(vec![(
            Ident::new("time_zone", false, sp),
            Expr::String("UTC".to_string())
        )])),
        HintClass::Semantic
    );
    assert_eq!(
        classify_hint(&Hint::Raw("CUSTOM_HINT".to_string())),
        HintClass::Semantic
    );
}

#[test]
fn cte_aware_dependency_extraction() {
    let sql = r#"
WITH base AS (
  SELECT id, user_id FROM lakehouse.bronze.orders
),
enriched AS (
  SELECT b.id, c.tier
  FROM base b
  INNER JOIN internal.dim.customers c ON b.user_id = c.id
  WHERE EXISTS (SELECT 1 FROM lakehouse.bronze.fraud_flags f WHERE f.order_id = b.id)
)
SELECT *
FROM enriched
WHERE id IN (SELECT order_id FROM lakehouse.bronze.refunds);
"#;

    let parsed = parse_file(sql);
    assert!(parsed.diagnostics.is_empty());
    let deps: Vec<String> = extract_file_dependencies(&parsed.value)
        .into_iter()
        .map(|d| d.display_name())
        .collect();

    assert_eq!(
        deps,
        vec![
            "lakehouse.bronze.orders",
            "internal.dim.customers",
            "lakehouse.bronze.fraud_flags",
            "lakehouse.bronze.refunds",
        ]
    );
}

#[test]
fn canonical_table_ref_resolves_4_parts() {
    let sp = Span::default();
    let tr = TableRef {
        parts: vec![
            Ident::new("Lakehouse", false, sp),
            Ident::new("Silver", false, sp),
            Ident::new("Orders", false, sp),
        ],
        span: sp,
    };
    let resolved = CanonicalTableRef::resolve(&tr, Some("prod_ml"), None, None).unwrap();
    assert_eq!(resolved.display_fqn(), "prod_ml.lakehouse.silver.orders");
}

#[test]
fn parses_canonical_sql_data_types() {
    assert_eq!(parse_data_type("BOOLEAN"), Some(DataType::Boolean));
    assert_eq!(
        parse_data_type("DECIMAL(18, 2)"),
        Some(DataType::Decimal {
            precision: 18,
            scale: 2
        })
    );
    assert_eq!(
        parse_data_type("DATETIME(6)"),
        Some(DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Ntz
        })
    );
    assert_eq!(
        parse_data_type("ARRAY<BIGINT>"),
        Some(DataType::Array(Box::new(DataType::BigInt)))
    );
    assert_eq!(
        parse_data_type("MAP<STRING, INT>"),
        Some(DataType::Map(
            Box::new(DataType::String),
            Box::new(DataType::Int)
        ))
    );
    assert_eq!(parse_data_type("VARIANT"), Some(DataType::Variant));
    assert_eq!(parse_data_type("BITMAP"), Some(DataType::Bitmap));

    let doris_overrides = parse_data_type(
        "ARRAY<STRUCT<field_name:VARCHAR(64),field_value:VARCHAR(512),effective_at:DATETIMEV2(6)>>",
    )
    .expect("doris struct parses");
    assert_eq!(
        doris_overrides,
        DataType::Array(Box::new(DataType::Struct(vec![
            ("field_name".to_string(), DataType::VarChar(64)),
            ("field_value".to_string(), DataType::VarChar(512)),
            (
                "effective_at".to_string(),
                DataType::Timestamp {
                    precision: 6,
                    tz: TimestampTz::Ntz,
                }
            ),
        ])))
    );

    let iceberg_overrides =
        parse_data_type("LIST<STRUCT<field_name:STRING,field_value:STRING,effective_at:DATETIME>>")
            .expect("iceberg list struct parses");
    assert!(karst_semantics::types_equivalent_for_target(
        &iceberg_overrides,
        &doris_overrides,
        karst_semantics::StorageTarget::Iceberg { format_version: 2 },
    ));

    let nested_names = parse_data_type(
        "ARRAY<STRUCT<name_id:VARCHAR(64),first_nickname_keys:ARRAY<VARCHAR(64)>,is_prior:BOOLEAN>>",
    )
    .expect("nested array inside struct parses");
    let wrong_field = parse_data_type(
        "ARRAY<STRUCT<name_id:VARCHAR(64),other_keys:ARRAY<VARCHAR(64)>,is_prior:BOOLEAN>>",
    )
    .expect("struct parses");
    assert!(!karst_semantics::types_equivalent_for_target(
        &nested_names,
        &wrong_field,
        karst_semantics::StorageTarget::DorisInternal,
    ));
    assert_eq!(parse_data_type("STRUCT<>"), None);
}

#[test]
fn binder_expands_select_star_tracks_cte_and_union_lineage() {
    let mut catalog = InMemoryCatalog::default();
    let orders_ref = CanonicalTableRef {
        metalake: Some("prod_ml".to_string()),
        catalog: Some("lakehouse".to_string()),
        schema: Some("bronze".to_string()),
        table: "orders".to_string(),
    };
    catalog.insert(TableMeta {
        table: orders_ref.clone(),
        storage: StorageKind::Iceberg,
        columns: vec![
            ColumnMeta {
                name: "order_id".to_string(),
                data_type: DataType::BigInt,
                nullable: false,
                comment: None,
                field_id: Some(1),
            },
            ColumnMeta {
                name: "amount".to_string(),
                data_type: DataType::Decimal {
                    precision: 18,
                    scale: 2,
                },
                nullable: true,
                comment: None,
                field_id: Some(2),
            },
        ],
        partition_keys: Vec::new(),
        properties: BTreeMap::new(),
        tags: BTreeSet::new(),
        upstream_version: None,
    });

    let ctx = BindContext {
        default_metalake: Some("prod_ml".to_string()),
        default_catalog: Some("lakehouse".to_string()),
        default_schema: None,
    };

    // 1. SELECT o.* expansion + CTE passthrough + aggregate/window inference
    let q = parse_query(
        r#"
        WITH staged AS (
          SELECT o.* FROM lakehouse.bronze.orders o
        )
        SELECT
          order_id,
          SUM(amount) AS total_amt,
          ROW_NUMBER() OVER (ORDER BY order_id) AS rn,
          CAST(amount AS DOUBLE) AS amt_dbl
        FROM staged
        GROUP BY order_id, amount
        "#,
    )
    .value
    .unwrap();
    let bound = bind_query(&q, &catalog, &ctx);
    assert!(bound.warnings.is_empty());
    let SetExpr::Select(cte_sel) = &bound.expanded_query.with[0].query.body else {
        panic!("expected CTE select");
    };
    assert_eq!(cte_sel.projection.len(), 2);
    assert_eq!(bound.columns.len(), 4);
    assert_eq!(bound.columns[0].data_type, Some(DataType::BigInt));
    assert_eq!(
        bound.columns[1].data_type,
        Some(DataType::Decimal {
            precision: 18,
            scale: 2
        })
    );
    assert_eq!(bound.columns[1].transform, TransformKind::Aggregate);
    assert_eq!(bound.columns[2].transform, TransformKind::Window);
    assert_eq!(bound.columns[2].data_type, Some(DataType::BigInt));
    assert_eq!(bound.columns[3].data_type, Some(DataType::Double));
    assert_eq!(
        bound.columns[1].origins,
        vec![ColumnOrigin {
            table: orders_ref.clone(),
            column: "amount".to_string(),
        }]
    );

    // 2. UNION ALL merges origins from both branches
    let refunds_ref = CanonicalTableRef {
        table: "refunds".to_string(),
        ..orders_ref.clone()
    };
    catalog.insert(TableMeta {
        table: refunds_ref.clone(),
        storage: StorageKind::Iceberg,
        columns: vec![ColumnMeta {
            name: "refund_amt".to_string(),
            data_type: DataType::Decimal {
                precision: 18,
                scale: 2,
            },
            nullable: false,
            comment: None,
            field_id: Some(1),
        }],
        partition_keys: Vec::new(),
        properties: BTreeMap::new(),
        tags: BTreeSet::new(),
        upstream_version: None,
    });
    let union_q = parse_query(
        "SELECT amount AS val FROM lakehouse.bronze.orders UNION ALL SELECT refund_amt AS val FROM lakehouse.bronze.refunds",
    )
    .value
    .unwrap();
    let bound_u = bind_query(&union_q, &catalog, &ctx);
    assert_eq!(bound_u.columns[0].origins.len(), 2);
}

#[test]
fn classifies_all_five_model_diff_categories_and_iceberg_non_drift() {
    let sp = Span::default();
    let doris_v1 = Some(StorageSpec::Doris(DorisStorageSpec {
        key_model: Some(DorisKeyModel {
            key_type: DorisKeyType::Unique,
            columns: vec![Ident::new("id", false, sp)],
        }),
        distributed_by: Some(DorisDistribution::Hash {
            columns: vec![Ident::new("id", false, sp)],
            buckets: DorisBuckets::Auto,
        }),
        ..DorisStorageSpec::default()
    }));
    let doris_v2_props = Some(StorageSpec::Doris(DorisStorageSpec {
        properties: vec![("replication_num".to_string(), "3".to_string())],
        ..match doris_v1.clone().unwrap() {
            StorageSpec::Doris(d) => d,
            _ => unreachable!(),
        }
    }));
    let doris_v3_buckets = Some(StorageSpec::Doris(DorisStorageSpec {
        distributed_by: Some(DorisDistribution::Hash {
            columns: vec![Ident::new("id", false, sp)],
            buckets: DorisBuckets::Count(16),
        }),
        ..match doris_v1.clone().unwrap() {
            StorageSpec::Doris(d) => d,
            _ => unreachable!(),
        }
    }));

    let col_id = ColumnMeta {
        name: "id".to_string(),
        data_type: DataType::BigInt,
        nullable: false,
        comment: None,
        field_id: None,
    };
    let col_small = ColumnMeta {
        name: "code".to_string(),
        data_type: DataType::TinyInt,
        nullable: true,
        comment: None,
        field_id: None,
    };
    let col_int = ColumnMeta {
        name: "code".to_string(),
        data_type: DataType::Int,
        nullable: true,
        comment: None,
        field_id: None,
    };
    let col_note = ColumnMeta {
        name: "note".to_string(),
        data_type: DataType::String,
        nullable: true,
        comment: None,
        field_id: None,
    };

    let base = ModelSnapshotSummary {
        data_hash: "d1".into(),
        physical_hash: "p1".into(),
        meta_hash: "m1".into(),
        storage: doris_v1.clone(),
        columns: vec![col_id.clone(), col_small],
    };

    // 1. NoChange
    assert_eq!(
        classify_model_diff(&base, &base, StorageTarget::DorisInternal).category,
        ChangeCategory::NoChange
    );

    // 2. MetadataOnly
    let meta_only = ModelSnapshotSummary {
        meta_hash: "m2".into(),
        ..base.clone()
    };
    assert_eq!(
        classify_model_diff(&base, &meta_only, StorageTarget::DorisInternal).category,
        ChangeCategory::MetadataOnly
    );

    // 3. OnlineAlter
    let online_alter = ModelSnapshotSummary {
        physical_hash: "p2".into(),
        storage: doris_v2_props,
        ..base.clone()
    };
    assert_eq!(
        classify_model_diff(&base, &online_alter, StorageTarget::DorisInternal).category,
        ChangeCategory::OnlineAlter
    );

    // 4. NonBreakingForward (additive nullable column + Iceberg TinyInt->Int non-drift)
    let additive_iceberg = ModelSnapshotSummary {
        data_hash: "d2".into(),
        columns: vec![col_id.clone(), col_int, col_note],
        ..base.clone()
    };
    let diff_nb = classify_model_diff(
        &base,
        &additive_iceberg,
        StorageTarget::Iceberg { format_version: 2 },
    );
    assert_eq!(diff_nb.category, ChangeCategory::NonBreakingForward);
    assert_eq!(diff_nb.added_columns, vec!["note".to_string()]);
    assert!(diff_nb.changed_types.is_empty());

    // 5. BreakingBackfill (immutable bucket change)
    let breaking_buckets = ModelSnapshotSummary {
        physical_hash: "p3".into(),
        storage: doris_v3_buckets,
        ..base.clone()
    };
    assert_eq!(
        classify_model_diff(&base, &breaking_buckets, StorageTarget::DorisInternal).category,
        ChangeCategory::BreakingBackfill
    );

    // 6. BreakingBackfill (removed column)
    let removed_col = ModelSnapshotSummary {
        data_hash: "d3".into(),
        columns: vec![col_id],
        ..base
    };
    assert_eq!(
        classify_model_diff(&meta_only, &removed_col, StorageTarget::DorisInternal).category,
        ChangeCategory::BreakingBackfill
    );
}

#[test]
fn classify_model_diff_with_mode_handles_forward_only_and_rejects_immutable_physical() {
    use karst_semantics::{classify_model_diff_with_mode, ChangeCategory, ModelSnapshotSummary};
    use karst_syntax::ast::{
        DorisBuckets, DorisDistribution, DorisKeyModel, DorisKeyType, DorisStorageSpec, Ident,
        StorageSpec,
    };
    use karst_syntax::Span;

    let id = |s: &str| Ident::new(s, false, Span::default());
    let doris_a = Some(StorageSpec::Doris(DorisStorageSpec {
        key_model: Some(DorisKeyModel {
            key_type: DorisKeyType::Unique,
            columns: vec![id("id")],
        }),
        distributed_by: Some(DorisDistribution::Hash {
            columns: vec![id("id")],
            buckets: DorisBuckets::Count(8),
        }),
        ..DorisStorageSpec::default()
    }));
    let doris_b = Some(StorageSpec::Doris(DorisStorageSpec {
        key_model: Some(DorisKeyModel {
            key_type: DorisKeyType::Unique,
            columns: vec![id("id"), id("tenant_id")],
        }),
        distributed_by: Some(DorisDistribution::Hash {
            columns: vec![id("id")],
            buckets: DorisBuckets::Count(8),
        }),
        ..DorisStorageSpec::default()
    }));

    let base = ModelSnapshotSummary {
        data_hash: "d1".into(),
        physical_hash: "p1".into(),
        meta_hash: "m1".into(),
        storage: doris_a,
        columns: vec![],
    };
    let logic_change = ModelSnapshotSummary {
        data_hash: "d2".into(),
        ..base.clone()
    };
    let fwd =
        classify_model_diff_with_mode(&base, &logic_change, StorageTarget::DorisInternal, true)
            .expect("query logic change allowed under forward-only");
    assert_eq!(fwd.category, ChangeCategory::ForwardOnly);

    let key_change = ModelSnapshotSummary {
        physical_hash: "p2".into(),
        storage: doris_b,
        ..base.clone()
    };
    let err = classify_model_diff_with_mode(&base, &key_change, StorageTarget::DorisInternal, true)
        .unwrap_err();
    assert!(err.contains("immutable physical change"), "{err}");
}

#[test]
fn binder_and_deps_trace_columns_inside_filter_clause() {
    let mut catalog = InMemoryCatalog::default();
    let tbl = CanonicalTableRef {
        metalake: None,
        catalog: Some("lh".into()),
        schema: Some("silver".into()),
        table: "claims".into(),
    };
    catalog.insert(TableMeta {
        table: tbl.clone(),
        storage: StorageKind::DorisInternal,
        columns: vec![
            ColumnMeta {
                name: "tenant_id".into(),
                data_type: DataType::String,
                nullable: false,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "amount".into(),
                data_type: DataType::Double,
                nullable: true,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "status".into(),
                data_type: DataType::String,
                nullable: true,
                comment: None,
                field_id: None,
            },
        ],
        partition_keys: vec![],
        tags: BTreeSet::new(),
        properties: BTreeMap::new(),
        upstream_version: None,
    });

    let sql = "SELECT tenant_id, SUM(amount) FILTER (WHERE status = 'active') AS active_amt FROM claims GROUP BY tenant_id";
    let items = parse_file(sql);
    assert!(items.diagnostics.is_empty(), "{:?}", items.diagnostics);
    let q = parse_query(sql).value.expect("query parses");

    let ctx = BindContext {
        default_metalake: None,
        default_catalog: Some("lh".into()),
        default_schema: Some("silver".into()),
    };
    let bound = bind_query(&q, &catalog, &ctx);
    assert!(bound.warnings.is_empty(), "{:?}", bound.warnings);
    let active_amt = bound
        .columns
        .iter()
        .find(|c| c.name == "active_amt")
        .expect("active_amt output");
    assert!(active_amt.origins.contains(&ColumnOrigin {
        table: tbl.clone(),
        column: "amount".into(),
    }));
    assert!(active_amt.origins.contains(&ColumnOrigin {
        table: tbl,
        column: "status".into(),
    }));

    let subq_sql =
        "SELECT COUNT(*) FILTER (WHERE EXISTS (SELECT 1 FROM silver.flags)) FROM bronze.events";
    let subq_items = parse_file(subq_sql);
    assert!(
        subq_items.diagnostics.is_empty(),
        "{:?}",
        subq_items.diagnostics
    );
    let deps: Vec<String> = extract_file_dependencies(&subq_items.value)
        .into_iter()
        .map(|r| r.display_name())
        .collect();
    assert!(deps.contains(&"silver.flags".to_string()), "{deps:?}");
    assert!(deps.contains(&"bronze.events".to_string()), "{deps:?}");
}

#[test]
fn lowercase_preserving_template_vars_and_safe_type_widenings() {
    use karst_semantics::{is_safe_type_widening, lowercase_preserving_template_vars};
    use karst_syntax::ast::{Ident, TableRef};

    assert_eq!(
        lowercase_preserving_template_vars("TENANT_${TENANT_SLUG}_PROD_${ENV_NAME}"),
        "tenant_${TENANT_SLUG}_prod_${ENV_NAME}"
    );
    assert_eq!(
        lowercase_preserving_template_vars("${PREFIX}_TABLE"),
        "${PREFIX}_table"
    );

    let sp = Span::default();
    let unquoted = TableRef {
        parts: vec![
            Ident::new("INTERNAL", false, sp),
            Ident::new("tenant_${TENANT_SLUG}", false, sp),
            Ident::new("PATIENTS", false, sp),
        ],
        span: sp,
    };
    let quoted = TableRef {
        parts: vec![
            Ident::new("internal", true, sp),
            Ident::new("tenant_${TENANT_SLUG}", true, sp),
            Ident::new("patients", true, sp),
        ],
        span: sp,
    };
    assert_eq!(
        CanonicalTableRef::resolve(&unquoted, None, None, None),
        CanonicalTableRef::resolve(&quoted, None, None, None)
    );

    assert!(is_safe_type_widening(&DataType::TinyInt, &DataType::BigInt));
    assert!(is_safe_type_widening(&DataType::Float, &DataType::Double));
    assert!(is_safe_type_widening(
        &DataType::VarChar(64),
        &DataType::VarChar(128)
    ));
    assert!(is_safe_type_widening(
        &DataType::VarChar(64),
        &DataType::String
    ));
    assert!(!is_safe_type_widening(
        &DataType::VarChar(128),
        &DataType::VarChar(64)
    ));
    assert!(!is_safe_type_widening(
        &DataType::String,
        &DataType::VarChar(64)
    ));
    assert!(is_safe_type_widening(
        &DataType::Decimal {
            precision: 10,
            scale: 2
        },
        &DataType::Decimal {
            precision: 14,
            scale: 4
        }
    ));
    assert!(!is_safe_type_widening(
        &DataType::Decimal {
            precision: 12,
            scale: 4
        },
        &DataType::Decimal {
            precision: 12,
            scale: 2
        }
    ));
    assert!(is_safe_type_widening(
        &DataType::Timestamp {
            precision: 0,
            tz: karst_semantics::TimestampTz::Ntz
        },
        &DataType::Timestamp {
            precision: 6,
            tz: karst_semantics::TimestampTz::Ntz
        }
    ));
    assert!(!is_safe_type_widening(&DataType::BigInt, &DataType::Int));
}

#[test]
fn doris_4_2_uuid_timestamp_ns_and_hidden_lakehouse_metadata_columns() {
    use karst_semantics::is_safe_type_widening;

    assert_eq!(parse_data_type("UUID"), Some(DataType::Uuid));
    assert_eq!(DataType::Uuid.display_sql(), "UUID");
    assert_eq!(
        parse_data_type("TIMESTAMP_NS"),
        Some(DataType::Timestamp {
            precision: 9,
            tz: TimestampTz::Ntz,
        })
    );
    assert_eq!(
        DataType::Timestamp {
            precision: 9,
            tz: TimestampTz::Ntz,
        }
        .display_sql(),
        "TIMESTAMP_NS"
    );
    assert_eq!(
        parse_data_type("TIMESTAMPTZ_NS"),
        Some(DataType::Timestamp {
            precision: 9,
            tz: TimestampTz::Utc,
        })
    );

    assert!(validate_type_for_storage(&DataType::Uuid, StorageTarget::DorisInternal).is_empty());
    assert!(validate_type_for_storage(
        &DataType::Uuid,
        StorageTarget::Iceberg { format_version: 2 }
    )
    .is_empty());

    let ts_ns = DataType::Timestamp {
        precision: 9,
        tz: TimestampTz::Ntz,
    };
    let ts_us = DataType::Timestamp {
        precision: 6,
        tz: TimestampTz::Ntz,
    };
    assert!(validate_type_for_storage(&ts_ns, StorageTarget::DorisInternal).is_empty());
    assert!(
        validate_type_for_storage(&ts_ns, StorageTarget::Iceberg { format_version: 3 }).is_empty()
    );
    assert!(
        !validate_type_for_storage(&ts_ns, StorageTarget::Iceberg { format_version: 2 }).is_empty()
    );

    assert!(is_safe_type_widening(&ts_us, &ts_ns));
    assert!(!is_safe_type_widening(&ts_ns, &ts_us));
    assert!(is_safe_type_widening(&DataType::Uuid, &DataType::String));
    assert!(is_safe_type_widening(
        &DataType::Uuid,
        &DataType::VarChar(36)
    ));
    assert!(!is_safe_type_widening(
        &DataType::Uuid,
        &DataType::VarChar(32)
    ));
    assert!(!is_safe_type_widening(&DataType::String, &DataType::Uuid));

    let mut catalog = InMemoryCatalog::default();
    let tbl = CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".into()),
        schema: Some("silver".into()),
        table: "events".into(),
    };
    catalog.insert(TableMeta {
        table: tbl,
        storage: StorageKind::Iceberg,
        columns: vec![ColumnMeta {
            name: "id".into(),
            data_type: DataType::Uuid,
            nullable: false,
            comment: None,
            field_id: None,
        }],
        partition_keys: vec![],
        tags: BTreeSet::new(),
        properties: BTreeMap::new(),
        upstream_version: None,
    });

    let ctx = BindContext {
        default_metalake: None,
        default_catalog: Some("azra_lake".into()),
        default_schema: Some("silver".into()),
    };
    let q_meta = parse_query(
        "SELECT id, UUID_V4() AS v4, UUID_V7() AS v7, __iceberg_file_path, __paimon_file_path, t.__paimon_row_index FROM events t",
    )
    .value
    .expect("query parses");
    let bound_meta = bind_query(&q_meta, &catalog, &ctx);
    assert!(bound_meta.warnings.is_empty(), "{:?}", bound_meta.warnings);
    assert_eq!(bound_meta.columns[0].data_type, Some(DataType::Uuid));
    assert_eq!(bound_meta.columns[1].data_type, Some(DataType::Uuid));
    assert_eq!(bound_meta.columns[2].data_type, Some(DataType::Uuid));
    assert_eq!(bound_meta.columns[3].data_type, Some(DataType::String));
    assert_eq!(bound_meta.columns[4].data_type, Some(DataType::String));
    assert_eq!(bound_meta.columns[5].data_type, Some(DataType::BigInt));

    let q_star = parse_query("SELECT * FROM events")
        .value
        .expect("star query");
    let bound_star = bind_query(&q_star, &catalog, &ctx);
    assert_eq!(bound_star.columns.len(), 1);
    assert_eq!(bound_star.columns[0].name, "id");
}

#[test]
fn wave2_array_agg_and_helpers_infer_array_types() {
    let mut catalog = InMemoryCatalog::default();
    let tbl = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".into()),
        schema: Some("tenant_demo".into()),
        table: "events".into(),
    };
    catalog.insert(TableMeta {
        table: tbl,
        storage: StorageKind::DorisInternal,
        columns: vec![
            ColumnMeta {
                name: "patient_id".into(),
                data_type: DataType::VarChar(64),
                nullable: false,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "code".into(),
                data_type: DataType::VarChar(64),
                nullable: true,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "codes".into(),
                data_type: DataType::Array(Box::new(DataType::VarChar(64))),
                nullable: true,
                comment: None,
                field_id: None,
            },
        ],
        partition_keys: vec![],
        tags: BTreeSet::new(),
        properties: BTreeMap::new(),
        upstream_version: None,
    });

    let ctx = BindContext {
        default_metalake: None,
        default_catalog: Some("internal".into()),
        default_schema: Some("tenant_demo".into()),
    };
    let q = parse_query(
        "SELECT \
         patient_id, \
         ARRAY_AGG(code) AS raw_codes, \
         ARRAY_COMPACT(ARRAY_DISTINCT(ARRAY_AGG(code))) AS clean_codes, \
         ARRAY_FLATTEN(ARRAY_AGG(codes)) AS flat_codes, \
         COALESCE(ARRAY_COMPACT(ARRAY_DISTINCT(ARRAY_AGG(code))), ARRAY()) AS coalesced_codes \
         FROM internal.tenant_demo.events \
         GROUP BY patient_id",
    )
    .value
    .expect("query parses");
    let bound = bind_query(&q, &catalog, &ctx);
    let col_type = |name: &str| {
        bound
            .columns
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("missing col {name}"))
            .data_type
            .clone()
    };
    let expected = Some(DataType::Array(Box::new(DataType::VarChar(64))));
    assert_eq!(col_type("raw_codes"), expected);
    assert_eq!(col_type("clean_codes"), expected);
    assert_eq!(col_type("flat_codes"), expected);
    assert_eq!(col_type("coalesced_codes"), expected);
}

#[test]
fn doris_42_function_type_and_transform_inference() {
    let mut catalog = InMemoryCatalog::default();
    let tbl = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".into()),
        schema: Some("tenant_demo".into()),
        table: "records".into(),
    };
    catalog.insert(TableMeta {
        table: tbl,
        storage: StorageKind::DorisInternal,
        columns: vec![
            ColumnMeta {
                name: "created_at".into(),
                data_type: DataType::Timestamp {
                    precision: 6,
                    tz: TimestampTz::Ntz,
                },
                nullable: false,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "initial_imaging_date".into(),
                data_type: DataType::Date,
                nullable: true,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "date_of_birth".into(),
                data_type: DataType::Date,
                nullable: true,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "name".into(),
                data_type: DataType::VarChar(64),
                nullable: true,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "tags".into(),
                data_type: DataType::Array(Box::new(DataType::String)),
                nullable: true,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "extra_tags".into(),
                data_type: DataType::Array(Box::new(DataType::String)),
                nullable: true,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "score".into(),
                data_type: DataType::Double,
                nullable: true,
                comment: None,
                field_id: None,
            },
        ],
        partition_keys: vec![],
        tags: BTreeSet::new(),
        properties: BTreeMap::new(),
        upstream_version: None,
    });

    let ctx = BindContext {
        default_metalake: None,
        default_catalog: Some("internal".into()),
        default_schema: Some("tenant_demo".into()),
    };
    let q = parse_query(
        "SELECT \
         DATEDIFF(DATE(created_at), initial_imaging_date) AS days_to_triage, \
         TIMESTAMPDIFF(YEAR, date_of_birth, CURDATE()) AS age, \
         IF(score > 0, name, 'fallback') AS chosen_name, \
         ARRAY_CONTAINS(tags, 'a') AS has_a, \
         ARRAY_SIZE(tags) AS tag_count, \
         ARRAY_CONCAT(tags, extra_tags) AS all_tags, \
         MAX_BY(name, created_at) AS latest_name, \
         LENGTH(name) AS name_len, \
         DATE_FORMAT(created_at, '%Y-%m') AS ym, \
         POWER(score, 2) AS score_sq, \
         NOW() AS run_ts \
         FROM internal.tenant_demo.records",
    )
    .value
    .expect("query parses");
    let bound = bind_query(&q, &catalog, &ctx);
    let col = |name: &str| {
        bound
            .columns
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("missing col {name}"))
    };
    assert_eq!(col("days_to_triage").data_type, Some(DataType::Int));
    assert_eq!(col("age").data_type, Some(DataType::BigInt));
    assert_eq!(col("chosen_name").data_type, Some(DataType::VarChar(64)));
    assert_eq!(col("has_a").data_type, Some(DataType::Boolean));
    assert_eq!(col("tag_count").data_type, Some(DataType::BigInt));
    assert_eq!(
        col("all_tags").data_type,
        Some(DataType::Array(Box::new(DataType::String)))
    );
    assert_eq!(col("latest_name").data_type, Some(DataType::VarChar(64)));
    assert_eq!(col("latest_name").transform, TransformKind::Aggregate);
    assert_eq!(col("name_len").data_type, Some(DataType::Int));
    assert_eq!(col("ym").data_type, Some(DataType::String));
    assert_eq!(col("score_sq").data_type, Some(DataType::Double));
    assert_eq!(
        col("run_ts").data_type,
        Some(DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Ntz,
        })
    );
}
