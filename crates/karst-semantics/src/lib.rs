//! Semantic contracts for `karst`: canonical DataTypes, Doris/Iceberg guards,
//! hint classification, 4-part catalog resolution, and CTE-aware dependency extraction.

pub mod binder;
pub mod catalog;
pub mod deps;
pub mod diff;
pub mod hint;
pub mod types;

pub use binder::{bind_query, BindContext, BoundColumn, BoundQuery, ColumnOrigin, TransformKind};
pub use catalog::{
    col_enum_values_property_key, col_tags_property_key, lowercase_preserving_template_vars,
    CanonicalTableRef, CatalogProvider, CatalogSnapshot, ColumnMeta, InMemoryCatalog,
    SemanticRelation, StorageKind, TableMeta, PROP_TABLE_COMMENT, PROP_TABLE_DOMAIN,
    PROP_TABLE_RELATIONS,
};
pub use deps::{extract_file_dependencies, extract_query_dependencies};
pub use diff::{
    classify_model_diff, classify_model_diff_with_mode, ChangeCategory, ModelSnapshotSummary,
    SchemaDiff,
};
pub use hint::{classify_hint, HintClass};
pub use types::{
    is_safe_type_widening, parse_data_type, types_equivalent_for_target, validate_type_for_storage,
    DataType, StorageTarget, TimestampTz,
};
