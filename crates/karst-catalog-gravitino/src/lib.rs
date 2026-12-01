//! Apache Gravitino REST + Iceberg REST Catalog client producing frozen `CatalogSnapshot`s.

pub mod client;
pub mod http;
pub mod json;
pub mod types;

pub use client::{CatalogInfo, GravitinoClient, IcebergRef, IcebergTableSnapshot, TableUpdate};
pub use http::{base64_encode, HttpAuth, HttpClient, HttpResponse};
pub use json::{parse_json, JsonValue};
pub use types::parse_gravitino_type;
