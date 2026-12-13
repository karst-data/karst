//! HTTP/1.1 + HTTPS (`rustls`) client with chunked decoding and OAuth2 client-credentials auth.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use karst_net::crypto::base64_encode;
use karst_net::{StreamTransport, TlsConfig, TlsMode};

use crate::json::{parse_json, JsonValue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpAuth {
    None,
    Bearer(String),
    Basic {
        user: String,
        password: String,
    },
    Simple(String),
    OAuth2ClientCredentials {
        token_url: String,
        client_id: String,
        client_secret: String,
        scope: Option<String>,
    },
}

impl HttpAuth {
    #[must_use]
    pub fn header_value(&self) -> Option<String> {
        match self {
            Self::None | Self::OAuth2ClientCredentials { .. } => None,
            Self::Bearer(tok) => Some(format!("Bearer {tok}")),
            Self::Basic { user, password } => {
                let creds = format!("{user}:{password}");
                Some(format!("Basic {}", base64_encode(creds.as_bytes())))
            }
            Self::Simple(user) => {
                let creds = format!("{user}:");
                Some(format!("Basic {}", base64_encode(creds.as_bytes())))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedOAuthToken {
    access_token: String,
    expires_at_epoch_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct HttpClient {
    pub timeout_secs: u64,
    pub auth: HttpAuth,
    pub tls: TlsConfig,
    oauth_cache: RefCell<Option<CachedOAuthToken>>,
}

impl Default for HttpClient {
    fn default() -> Self {
        Self {
            timeout_secs: 30,
            auth: HttpAuth::None,
            tls: TlsConfig::default(),
            oauth_cache: RefCell::new(None),
        }
    }
}

impl HttpClient {
    #[must_use]
    pub fn new(auth: HttpAuth) -> Self {
        Self {
            auth,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_tls(mut self, tls: TlsConfig) -> Self {
        self.tls = tls;
        self
    }

    fn resolve_auth_header(&self) -> Result<Option<String>, String> {
        match &self.auth {
            HttpAuth::OAuth2ClientCredentials {
                token_url,
                client_id,
                client_secret,
                scope,
            } => {
                let now = now_epoch_secs();
                if let Some(ref cached) = *self.oauth_cache.borrow() {
                    if now < cached.expires_at_epoch_secs {
                        return Ok(Some(format!("Bearer {}", cached.access_token)));
                    }
                }

                let mut form = format!(
                    "grant_type=client_credentials&client_id={}&client_secret={}",
                    form_urlencode(client_id),
                    form_urlencode(client_secret)
                );
                if let Some(sc) = scope.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let _ = write!(form, "&scope={}", form_urlencode(sc));
                }

                let token_client = HttpClient {
                    timeout_secs: self.timeout_secs,
                    auth: HttpAuth::None,
                    tls: self.tls.clone(),
                    oauth_cache: RefCell::new(None),
                };
                let resp = token_client.request(
                    "POST",
                    token_url,
                    &[("Content-Type", "application/x-www-form-urlencoded")],
                    Some(form.as_bytes()),
                )?;
                let body_str = String::from_utf8_lossy(&resp.body);
                if resp.status >= 400 {
                    return Err(format!(
                        "OAuth2 token request `{token_url}` returned HTTP {}: {body_str}",
                        resp.status
                    ));
                }
                let json = parse_json(&body_str)?;
                let access_token = json
                    .get("access_token")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
                    .ok_or_else(|| "OAuth2 token response missing `access_token`".to_string())?;
                let expires_in = json
                    .get("expires_in")
                    .and_then(JsonValue::as_i64)
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(3600);
                let ttl = if expires_in > 30 {
                    expires_in - 30
                } else {
                    expires_in / 2
                };
                *self.oauth_cache.borrow_mut() = Some(CachedOAuthToken {
                    access_token: access_token.clone(),
                    expires_at_epoch_secs: now.saturating_add(ttl),
                });
                Ok(Some(format!("Bearer {access_token}")))
            }
            other => Ok(other.header_value()),
        }
    }

    pub fn request(
        &self,
        method: &str,
        url: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, String> {
        let has_auth = extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
        let auth_header = if !has_auth {
            self.resolve_auth_header()?
        } else {
            None
        };

        let (is_https, host, port, path) = parse_url(url)?;
        let addr = format!("{host}:{port}");
        let tcp =
            TcpStream::connect(&addr).map_err(|e| format!("HTTP connect `{addr}` failed: {e}"))?;
        if self.timeout_secs > 0 {
            let dur = Duration::from_secs(self.timeout_secs);
            let _ = tcp.set_read_timeout(Some(dur));
            let _ = tcp.set_write_timeout(Some(dur));
        }

        let mut stream = if is_https {
            let mut tls_cfg = self.tls.clone();
            if tls_cfg.mode == TlsMode::Disable {
                tls_cfg.mode = TlsMode::VerifyFull;
            }
            StreamTransport::upgrade_tls(tcp, &host, &tls_cfg)?
        } else {
            StreamTransport::plain(tcp)
        };

        let host_header = if (host.contains(':')) && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };

        let mut req_head = String::new();
        let _ = write!(req_head, "{method} {path} HTTP/1.1\r\n");
        let _ = write!(req_head, "Host: {host_header}\r\n");
        req_head.push_str("Accept: application/vnd.gravitino.v1+json, application/json\r\n");
        req_head.push_str("Connection: close\r\n");

        let mut has_content_type = false;
        for (k, v) in extra_headers {
            if k.eq_ignore_ascii_case("content-type") {
                has_content_type = true;
            }
            let _ = write!(req_head, "{k}: {v}\r\n");
        }
        if let Some(auth_val) = auth_header {
            let _ = write!(req_head, "Authorization: {auth_val}\r\n");
        }
        if let Some(payload) = body {
            if !has_content_type {
                req_head.push_str("Content-Type: application/json\r\n");
            }
            let _ = write!(req_head, "Content-Length: {}\r\n", payload.len());
        }
        req_head.push_str("\r\n");

        stream
            .write_all(req_head.as_bytes())
            .map_err(|e| format!("HTTP write header failed: {e}"))?;
        if let Some(payload) = body {
            stream
                .write_all(payload)
                .map_err(|e| format!("HTTP write body failed: {e}"))?;
        }
        let _ = stream.flush();

        read_http_response(&mut stream)
    }
}

pub fn parse_http_url(url: &str) -> Result<(String, u16, String), String> {
    let (_, host, port, path) = parse_url(url)?;
    Ok((host, port, path))
}

pub fn parse_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (is_https, default_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, 443u16, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, 80u16, r)
    } else {
        return Err(format!("expected http:// or https:// URL, got `{url}`"));
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = if authority.starts_with('[') {
        if let Some(end_bracket) = authority.find(']') {
            let h = &authority[1..end_bracket];
            let after = &authority[end_bracket + 1..];
            let p = if let Some(port_str) = after.strip_prefix(':') {
                port_str
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port in URL `{url}`"))?
            } else {
                default_port
            };
            (h.to_string(), p)
        } else {
            return Err(format!("invalid IPv6 host in URL `{url}`"));
        }
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port in URL `{url}`"))?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        return Err(format!("empty host in URL `{url}`"));
    }
    Ok((is_https, host, port, path))
}

fn read_http_response(stream: &mut impl Read) -> Result<HttpResponse, String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = stream
            .read(&mut buf)
            .map_err(|e| format!("HTTP read header failed: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while reading HTTP response headers".to_string());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }

    let head_str = std::str::from_utf8(&raw[..header_end])
        .map_err(|_| "invalid UTF-8 in HTTP response headers".to_string())?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_string())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line `{status_line}`"))?;

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let mut body_buf = raw[header_end + 4..].to_vec();

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        decode_chunked_body(stream, &mut body_buf)?
    } else if let Some(cl_str) = headers.get("content-length") {
        let len = cl_str
            .parse::<usize>()
            .map_err(|_| format!("invalid Content-Length `{cl_str}`"))?;
        while body_buf.len() < len {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("HTTP read body failed: {e}"))?;
            if n == 0 {
                return Err("unexpected EOF while reading Content-Length body".to_string());
            }
            body_buf.extend_from_slice(&buf[..n]);
        }
        body_buf.truncate(len);
        body_buf
    } else {
        loop {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("HTTP read body failed: {e}"))?;
            if n == 0 {
                break;
            }
            body_buf.extend_from_slice(&buf[..n]);
        }
        body_buf
    };

    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

fn decode_chunked_body(stream: &mut impl Read, pending: &mut Vec<u8>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    let mut buf = [0u8; 4096];

    loop {
        while find_subslice(&pending[cursor..], b"\r\n").is_none() {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("HTTP chunked size read failed: {e}"))?;
            if n == 0 {
                return Err("unexpected EOF in HTTP chunked stream".to_string());
            }
            pending.extend_from_slice(&buf[..n]);
        }
        let line_rel = find_subslice(&pending[cursor..], b"\r\n").unwrap_or(0);
        let size_line = std::str::from_utf8(&pending[cursor..cursor + line_rel])
            .map_err(|_| "invalid UTF-8 in chunk size".to_string())?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| format!("invalid chunk length `{hex_part}`"))?;
        cursor += line_rel + 2;

        if chunk_len == 0 {
            break;
        }

        let needed = cursor + chunk_len + 2;
        while pending.len() < needed {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("HTTP chunked payload read failed: {e}"))?;
            if n == 0 {
                return Err("unexpected EOF in HTTP chunked payload".to_string());
            }
            pending.extend_from_slice(&buf[..n]);
        }
        out.extend_from_slice(&pending[cursor..cursor + chunk_len]);
        cursor += chunk_len + 2;
    }

    Ok(out)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn form_urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => {
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}
