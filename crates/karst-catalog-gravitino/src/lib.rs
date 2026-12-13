//! Apache Gravitino REST + Iceberg REST Catalog client producing frozen `CatalogSnapshot`s.

pub mod client;
pub mod http;
pub mod json;
pub mod types;

pub use client::{
    CatalogInfo, GravitinoClient, IcebergRef, IcebergTableSnapshot, PromotionMetadata, TableUpdate,
};
pub use http::{base64_encode, HttpAuth, HttpClient, HttpResponse};
pub use json::{parse_json, JsonValue};
pub use karst_net::{TlsConfig, TlsMode};
pub use types::parse_gravitino_type;
