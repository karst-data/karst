use karst_semantics::{
    classify_hint, extract_file_dependencies, types_equivalent_for_target,
    validate_type_for_storage, CanonicalTableRef, DataType, HintClass, StorageTarget, TimestampTz,
};
use karst_syntax::ast::{Expr, Hint, Ident, TableRef};
use karst_syntax::{parse_file, Span};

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
