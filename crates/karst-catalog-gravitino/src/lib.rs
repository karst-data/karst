//! Apache Gravitino REST + Iceberg REST Catalog client producing frozen `CatalogSnapshot`s.

pub mod client;
pub mod http;
pub mod json;
pub mod types;

pub use client::{
    plan_table_metadata_push, plan_table_metadata_push_with_options, CatalogInfo, ColumnSchemaSpec,
    GravitinoClient, IcebergRef, IcebergTableSnapshot, PlanPushOptions, PromotionMetadata,
    PushOptions, PushSummary, TableMetadataPushPlan, TableUpdate,
};
pub use http::{base64_encode, HttpAuth, HttpClient, HttpResponse};
pub use json::{parse_json, JsonValue};
pub use karst_net::{TlsConfig, TlsMode};
pub use types::{format_gravitino_type, parse_gravitino_type};
