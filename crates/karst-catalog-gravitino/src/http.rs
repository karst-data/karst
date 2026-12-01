//! Minimal pure-Rust HTTP/1.1 client over `std::net::TcpStream` with chunked decoding.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpAuth {
    None,
    Bearer(String),
    Basic { user: String, password: String },
    Simple(String),
}

impl HttpAuth {
    #[must_use]
    pub fn header_value(&self) -> Option<String> {
        match self {
            Self::None => None,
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
pub struct HttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct HttpClient {
    pub timeout_secs: u64,
    pub auth: HttpAuth,
}

impl Default for HttpClient {
    fn default() -> Self {
        Self {
            timeout_secs: 30,
            auth: HttpAuth::None,
        }
    }
}

impl HttpClient {
    pub fn request(
        &self,
        method: &str,
        url: &str,
        extra_headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, String> {
        let (host, port, path) = parse_http_url(url)?;
        let addr = format!("{host}:{port}");
        let mut stream =
            TcpStream::connect(&addr).map_err(|e| format!("HTTP connect `{addr}` failed: {e}"))?;
        if self.timeout_secs > 0 {
            let dur = Duration::from_secs(self.timeout_secs);
            let _ = stream.set_read_timeout(Some(dur));
            let _ = stream.set_write_timeout(Some(dur));
        }

        let host_header = if (host.contains(':')) && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };

        let mut req_head = String::new();
        let _ = write!(req_head, "{method} {path} HTTP/1.1\r\n");
        let _ = write!(req_head, "Host: {host_header}\r\n");
        req_head.push_str("Accept: application/json\r\n");
        req_head.push_str("Connection: close\r\n");

        let mut has_content_type = false;
        let mut has_auth = false;
        for (k, v) in extra_headers {
            if k.eq_ignore_ascii_case("content-type") {
                has_content_type = true;
            }
            if k.eq_ignore_ascii_case("authorization") {
                has_auth = true;
            }
            let _ = write!(req_head, "{k}: {v}\r\n");
        }
        if !has_auth {
            if let Some(auth_val) = self.auth.header_value() {
                let _ = write!(req_head, "Authorization: {auth_val}\r\n");
            }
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
    if url.starts_with("https://") {
        return Err(
            "https:// is not supported by the pure-std client yet; use an HTTP proxy/sidecar or http://"
                .to_string(),
        );
    }
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("expected http:// URL, got `{url}`"))?;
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
                80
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
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        return Err(format!("empty host in URL `{url}`"));
    }
    Ok((host, port, path))
}

fn read_http_response(stream: &mut TcpStream) -> Result<HttpResponse, String> {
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

fn decode_chunked_body(stream: &mut TcpStream, pending: &mut Vec<u8>) -> Result<Vec<u8>, String> {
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

#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let idx0 = (b0 >> 2) as usize;
        let idx1 = (((b0 & 0x03) << 4) | (b1 >> 4)) as usize;
        let idx2 = (((b1 & 0x0f) << 2) | (b2 >> 6)) as usize;
        let idx3 = (b2 & 0x3f) as usize;

        out.push(TABLE[idx0] as char);
        out.push(TABLE[idx1] as char);
        out.push(if chunk.len() > 1 {
            TABLE[idx2] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[idx3] as char
        } else {
            '='
        });
    }
    out
}
