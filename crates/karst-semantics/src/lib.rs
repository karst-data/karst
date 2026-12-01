//! Semantic contracts for `karst`: canonical DataTypes, Doris/Iceberg guards,
//! hint classification, 4-part catalog resolution, and CTE-aware dependency extraction.

pub mod catalog;
pub mod deps;
pub mod hint;
pub mod types;

pub use catalog::{
    CanonicalTableRef, CatalogProvider, CatalogSnapshot, ColumnMeta, InMemoryCatalog, StorageKind,
    TableMeta,
};
pub use deps::{extract_file_dependencies, extract_query_dependencies};
pub use hint::{classify_hint, HintClass};
pub use types::{
    types_equivalent_for_target, validate_type_for_storage, DataType, StorageTarget, TimestampTz,
};
