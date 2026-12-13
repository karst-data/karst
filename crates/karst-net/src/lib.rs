//! Shared TLS transport and pure-Rust cryptographic primitives for Karst wire clients.

pub mod crypto;
pub mod tls;

pub use crypto::{
    base64_decode, base64_encode, constant_time_eq, hmac_sha256, pbkdf2_hmac_sha256,
    random_nonce_base64, sha256,
};
pub use tls::{StreamTransport, TlsConfig, TlsMode};
