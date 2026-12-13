//! Shared `rustls` TLS upgrade & `StreamTransport` for Postgres, Doris FE, and Gravitino.

use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, Error as TlsError,
    RootCertStore, SignatureScheme, StreamOwned,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsMode {
    #[default]
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl TlsMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disable" | "disabled" | "off" | "false" | "none" => Ok(Self::Disable),
            "prefer" | "preferred" => Ok(Self::Prefer),
            "require" | "required" | "on" | "true" => Ok(Self::Require),
            "verify-ca" | "verify_ca" | "verifyca" => Ok(Self::VerifyCa),
            "verify-full" | "verify_full" | "verifyfull" | "verify-identity" => Ok(Self::VerifyFull),
            other => Err(format!(
                "unsupported TLS mode `{other}` (expected disable|prefer|require|verify-ca|verify-full)"
            )),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TlsConfig {
    pub mode: TlsMode,
    pub ca_cert_path: Option<String>,
    pub client_cert_path: Option<String>,
    pub client_key_path: Option<String>,
    pub server_name: Option<String>,
}

pub enum StreamTransport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    ServerTls(Box<StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl fmt::Debug for StreamTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(_) => f.write_str("StreamTransport::Plain(..)"),
            Self::Tls(_) => f.write_str("StreamTransport::Tls(..)"),
            Self::ServerTls(_) => f.write_str("StreamTransport::ServerTls(..)"),
        }
    }
}

impl StreamTransport {
    #[must_use]
    pub fn plain(stream: TcpStream) -> Self {
        Self::Plain(stream)
    }

    #[must_use]
    pub fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_) | Self::ServerTls(_))
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_read_timeout(dur),
            Self::Tls(s) => s.sock.set_read_timeout(dur),
            Self::ServerTls(s) => s.sock.set_read_timeout(dur),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_write_timeout(dur),
            Self::Tls(s) => s.sock.set_write_timeout(dur),
            Self::ServerTls(s) => s.sock.set_write_timeout(dur),
        }
    }

    pub fn upgrade_tls(mut stream: TcpStream, host: &str, cfg: &TlsConfig) -> Result<Self, String> {
        let client_cfg = build_client_config(cfg)?;
        let target_host = cfg
            .server_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(host);
        let server_name = ServerName::try_from(target_host.to_string())
            .map_err(|_| format!("invalid TLS server name `{target_host}`"))?;
        let mut conn = ClientConnection::new(Arc::new(client_cfg), server_name)
            .map_err(|e| format!("TLS connection init failed: {e}"))?;
        while conn.is_handshaking() {
            conn.complete_io(&mut stream)
                .map_err(|e| format!("TLS handshake failed: {e}"))?;
        }
        Ok(Self::Tls(Box::new(StreamOwned::new(conn, stream))))
    }
}

impl Read for StreamTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
            Self::ServerTls(s) => s.read(buf),
        }
    }
}

impl Write for StreamTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
            Self::ServerTls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
            Self::ServerTls(s) => s.flush(),
        }
    }
}

pub fn build_client_config(cfg: &TlsConfig) -> Result<ClientConfig, String> {
    // Keep `ring` as the TLS crypto backend so static musl & Nix builds avoid CMake/aws-lc-rs.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let base = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol config error: {e}"))?;

    let wants_client_auth = match (&cfg.client_cert_path, &cfg.client_key_path) {
        (Some(cert_path), Some(key_path)) => Some((cert_path.as_str(), key_path.as_str())),
        (None, None) => None,
        _ => {
            return Err(
                "both `client_cert_path` and `client_key_path` must be set for mTLS".to_string(),
            )
        }
    };

    let mut client_cfg = match cfg.mode {
        TlsMode::Disable => {
            return Err("cannot build TLS ClientConfig when TlsMode::Disable".to_string())
        }
        TlsMode::Prefer | TlsMode::Require => {
            let verifier = Arc::new(AcceptAnyCertVerifier { provider });
            let with_verifier = base.dangerous().with_custom_certificate_verifier(verifier);
            finish_client_auth(with_verifier, wants_client_auth)?
        }
        TlsMode::VerifyCa => {
            let roots = Arc::new(load_root_store(cfg.ca_cert_path.as_deref())?);
            let inner = WebPkiServerVerifier::builder_with_provider(roots, Arc::clone(&provider))
                .build()
                .map_err(|e| format!("WebPKI verifier init failed: {e}"))?;
            let verifier = Arc::new(VerifyCaOnlyVerifier { inner });
            let with_verifier = base.dangerous().with_custom_certificate_verifier(verifier);
            finish_client_auth(with_verifier, wants_client_auth)?
        }
        TlsMode::VerifyFull => {
            let roots = load_root_store(cfg.ca_cert_path.as_deref())?;
            let with_roots = base.with_root_certificates(roots);
            finish_client_auth(with_roots, wants_client_auth)?
        }
    };

    client_cfg.alpn_protocols.clear();
    Ok(client_cfg)
}

fn finish_client_auth(
    builder: rustls::ConfigBuilder<ClientConfig, rustls::client::WantsClientCert>,
    client_auth: Option<(&str, &str)>,
) -> Result<ClientConfig, String> {
    match client_auth {
        Some((cert_path, key_path)) => {
            let certs = load_certs(cert_path)?;
            let key = load_private_key(key_path)?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| format!("client mTLS cert/key error: {e}"))
        }
        None => Ok(builder.with_no_client_auth()),
    }
}

pub fn load_root_store(ca_cert_path: Option<&str>) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    if let Some(path) = ca_cert_path {
        let certs = load_certs(path)?;
        if certs.is_empty() {
            return Err(format!("no certificates found in CA file `{path}`"));
        }
        let (added, _) = roots.add_parsable_certificates(certs);
        if added == 0 {
            return Err(format!(
                "failed to parse any valid CA certificate in `{path}`"
            ));
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    Ok(roots)
}

pub fn load_certs(path: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let file = File::open(path).map_err(|e| format!("open cert `{path}` failed: {e}"))?;
    let mut reader = BufReader::new(file);
    rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("parse PEM certs in `{path}` failed: {e}"))
}

pub fn load_private_key(path: &str) -> Result<PrivateKeyDer<'static>, String> {
    let file = File::open(path).map_err(|e| format!("open key `{path}` failed: {e}"))?;
    let mut reader = BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|e| format!("parse PEM private key in `{path}` failed: {e}"))?
        .ok_or_else(|| format!("no private key found in `{path}`"))
}

/// Build a `rustls::ServerConfig` from in-memory PEM certificate & private key strings
/// (primarily for loopback TLS tests).
pub fn build_server_config_from_pem(
    cert_pem: &str,
    key_pem: &str,
) -> Result<Arc<rustls::ServerConfig>, String> {
    let mut cert_reader = BufReader::new(cert_pem.as_bytes());
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("parse server PEM certs failed: {e}"))?;
    let mut key_reader = BufReader::new(key_pem.as_bytes());
    let key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|e| format!("parse server PEM key failed: {e}"))?
        .ok_or_else(|| "no private key found in server PEM".to_string())?;
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("server TLS protocol config error: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("server TLS cert/key error: {e}"))?;
    Ok(Arc::new(cfg))
}

/// Complete a server-side `rustls` handshake over `stream` (primarily for loopback TLS tests).
pub fn accept_tls_stream(
    server_cfg: Arc<rustls::ServerConfig>,
    mut stream: TcpStream,
) -> Result<StreamTransport, String> {
    let mut conn = rustls::ServerConnection::new(server_cfg)
        .map_err(|e| format!("server TLS init failed: {e}"))?;
    while conn.is_handshaking() {
        conn.complete_io(&mut stream)
            .map_err(|e| format!("server TLS handshake failed: {e}"))?;
    }
    Ok(StreamTransport::ServerTls(Box::new(StreamOwned::new(
        conn, stream,
    ))))
}

#[derive(Debug)]
struct AcceptAnyCertVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for AcceptAnyCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct VerifyCaOnlyVerifier {
    inner: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for VerifyCaOnlyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        match self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(ok) => Ok(ok),
            Err(TlsError::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            Err(e) => Err(e),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}
