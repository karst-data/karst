//! Pure-Rust Doris HTTP/HTTPS Stream Load client (CSV / JSON) with `100-continue`
//! handshake, `307` FE->BE redirect handling, TLS, and Bearer/Basic auth.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use karst_net::crypto::base64_encode;
use karst_net::{StreamTransport, TlsConfig, TlsMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamLoadFormat {
    Csv,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamLoadConfig {
    pub fe_host: String,
    pub fe_port: u16,
    pub user: String,
    pub password: String,
    pub bearer_token: Option<String>,
    pub database: String,
    pub table: String,
    pub label: String,
    pub column_separator: String,
    pub columns: Vec<String>,
    pub format: StreamLoadFormat,
    pub timeout_secs: u64,
    pub tls: TlsConfig,
    /// Optional host rewrite when following a `307`/`302` FE->BE redirect
    /// (useful behind port-forwarding or NAT where BE's registered IP is private).
    pub redirect_host_override: Option<String>,
}

impl Default for StreamLoadConfig {
    fn default() -> Self {
        Self {
            fe_host: "127.0.0.1".to_string(),
            fe_port: 8030,
            user: "root".to_string(),
            password: String::new(),
            bearer_token: None,
            database: String::new(),
            table: String::new(),
            label: "karst_load".to_string(),
            column_separator: ",".to_string(),
            columns: Vec::new(),
            format: StreamLoadFormat::Csv,
            timeout_secs: 60,
            tls: TlsConfig::default(),
            redirect_host_override: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamLoadResponse {
    pub txn_id: Option<i64>,
    pub label: String,
    pub status: String,
    pub message: String,
    pub number_loaded_rows: u64,
    pub number_filtered_rows: u64,
}

pub fn stream_load(cfg: &StreamLoadConfig, payload: &[u8]) -> Result<StreamLoadResponse, String> {
    let scheme = if cfg.tls.mode != TlsMode::Disable {
        "https"
    } else {
        "http"
    };
    let mut url = format!(
        "{scheme}://{}:{}/api/{}/{}/_stream_load",
        cfg.fe_host, cfg.fe_port, cfg.database, cfg.table
    );

    for attempt in 0..3 {
        let resp = send_put_stream_load(cfg, &url, payload, attempt > 0)?;
        if resp.status == 307 || resp.status == 302 {
            let loc = resp.headers.get("location").ok_or_else(|| {
                format!(
                    "Doris Stream Load redirect {} missing Location",
                    resp.status
                )
            })?;
            url = loc.clone();
            continue;
        }
        let body_str = String::from_utf8_lossy(&resp.body).to_string();
        if resp.status >= 400 {
            return Err(format!(
                "Doris Stream Load HTTP {} from `{url}`: {body_str}",
                resp.status
            ));
        }
        return parse_stream_load_response(&body_str, &cfg.label);
    }

    Err("Doris Stream Load exceeded maximum FE->BE redirects".to_string())
}

struct RawHttpResp {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn send_put_stream_load(
    cfg: &StreamLoadConfig,
    url: &str,
    payload: &[u8],
    is_redirect: bool,
) -> Result<RawHttpResp, String> {
    let (is_https, parsed_host, port, path) = parse_http_url(url)?;
    let host = if is_redirect {
        cfg.redirect_host_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or(parsed_host, str::to_string)
    } else {
        parsed_host
    };
    let addr = format!("{host}:{port}");
    let tcp = TcpStream::connect(&addr)
        .map_err(|e| format!("Stream Load connect `{addr}` failed: {e}"))?;
    let full_timeout = (cfg.timeout_secs > 0).then(|| Duration::from_secs(cfg.timeout_secs));
    if let Some(dur) = full_timeout {
        let _ = tcp.set_read_timeout(Some(dur));
        let _ = tcp.set_write_timeout(Some(dur));
    }

    let mut stream = if is_https {
        let mut tls_cfg = cfg.tls.clone();
        if tls_cfg.mode == TlsMode::Disable {
            tls_cfg.mode = TlsMode::VerifyFull;
        }
        StreamTransport::upgrade_tls(tcp, &host, &tls_cfg)?
    } else {
        StreamTransport::plain(tcp)
    };

    let auth_header = match cfg
        .bearer_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(tok) => format!("Bearer {tok}"),
        None => {
            let creds = format!("{}:{}", cfg.user, cfg.password);
            format!("Basic {}", base64_encode(creds.as_bytes()))
        }
    };

    let host_header = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    let mut head = String::new();
    let _ = write!(head, "PUT {path} HTTP/1.1\r\n");
    let _ = write!(head, "Host: {host_header}\r\n");
    let _ = write!(head, "Authorization: {auth_header}\r\n");
    let _ = write!(head, "label: {}\r\n", cfg.label);
    let _ = write!(head, "column_separator: {}\r\n", cfg.column_separator);
    match cfg.format {
        StreamLoadFormat::Csv => {}
        StreamLoadFormat::Json => {
            head.push_str("format: json\r\n");
            head.push_str("strip_outer_array: true\r\n");
        }
    }
    if !cfg.columns.is_empty() {
        let _ = write!(head, "columns: {}\r\n", cfg.columns.join(", "));
    }
    head.push_str("Expect: 100-continue\r\n");
    let _ = write!(head, "Content-Length: {}\r\n", payload.len());
    head.push_str("Connection: close\r\n\r\n");

    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("Stream Load write header failed: {e}"))?;
    let _ = stream.flush();

    // Wait briefly for `100 Continue` or an immediate `307`/`4xx`/`5xx` redirect/error
    // before streaming payload bytes.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut body_sent = false;
    let head_end;

    loop {
        match stream.read(&mut buf) {
            Ok(0) => {
                return Err("unexpected EOF reading Stream Load response".to_string());
            }
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let chunk_head = String::from_utf8_lossy(&raw[..pos]);
                    if chunk_head.starts_with("HTTP/1.1 100")
                        || chunk_head.starts_with("HTTP/1.0 100")
                    {
                        raw.drain(..pos + 4);
                        let _ = stream.set_read_timeout(full_timeout);
                        if !body_sent {
                            stream
                                .write_all(payload)
                                .map_err(|e| format!("Stream Load write payload failed: {e}"))?;
                            let _ = stream.flush();
                            body_sent = true;
                        }
                        if let Some(pos2) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            head_end = pos2;
                            break;
                        }
                        continue;
                    }
                    let _ = stream.set_read_timeout(full_timeout);
                    head_end = pos;
                    break;
                }
            }
            Err(e)
                if !body_sent
                    && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                let _ = stream.set_read_timeout(full_timeout);
                stream
                    .write_all(payload)
                    .map_err(|err| format!("Stream Load write payload failed: {err}"))?;
                let _ = stream.flush();
                body_sent = true;
            }
            Err(e) => return Err(format!("Stream Load read failed: {e}")),
        }
    }

    let head_str = String::from_utf8_lossy(&raw[..head_end]);
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed Stream Load HTTP status `{status_line}`"))?;

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let mut body = raw[head_end + 4..].to_vec();
    if let Some(cl_str) = headers.get("content-length") {
        let len = cl_str.parse::<usize>().unwrap_or(0);
        while body.len() < len {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("Stream Load read body failed: {e}"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        body.truncate(len);
    } else {
        loop {
            let n = stream
                .read(&mut buf)
                .map_err(|e| format!("Stream Load read body failed: {e}"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
    }

    Ok(RawHttpResp {
        status,
        headers,
        body,
    })
}

fn parse_stream_load_response(
    body: &str,
    default_label: &str,
) -> Result<StreamLoadResponse, String> {
    let status = extract_json_str(body, "Status").unwrap_or_default();
    let label = extract_json_str(body, "Label").unwrap_or_else(|| default_label.to_string());
    let message = extract_json_str(body, "Message").unwrap_or_default();
    let txn_id = extract_json_i64(body, "TxnId");
    let number_loaded_rows = extract_json_u64(body, "NumberLoadedRows").unwrap_or(0);
    let number_filtered_rows = extract_json_u64(body, "NumberFilteredRows").unwrap_or(0);

    if !status.eq_ignore_ascii_case("Success") && !status.eq_ignore_ascii_case("Publish Timeout") {
        return Err(format!(
            "Doris Stream Load `{label}` failed with Status=`{status}`: {message}"
        ));
    }

    Ok(StreamLoadResponse {
        txn_id,
        label,
        status,
        message,
        number_loaded_rows,
        number_filtered_rows,
    })
}

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let idx = body.find(&needle)?;
    let after_key = &body[idx + needle.len()..];
    let colon = after_key.find(':')?;
    let val_start = after_key[colon + 1..].trim_start();
    let rest = val_start.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        if c == '"' {
            return Some(out);
        }
        if c == '\\' {
            if let Some(esc) = chars.next() {
                out.push(esc);
            }
        } else {
            out.push(c);
        }
    }
    None
}

fn extract_json_i64(body: &str, key: &str) -> Option<i64> {
    let needle = format!("\"{key}\"");
    let idx = body.find(&needle)?;
    let after_key = &body[idx + needle.len()..];
    let colon = after_key.find(':')?;
    let val_start = after_key[colon + 1..].trim_start();
    let num_str: String = val_start
        .chars()
        .take_while(|c| *c == '-' || c.is_ascii_digit())
        .collect();
    num_str.parse().ok()
}

fn extract_json_u64(body: &str, key: &str) -> Option<u64> {
    extract_json_i64(body, key).and_then(|v| u64::try_from(v).ok())
}

fn parse_http_url(url: &str) -> Result<(bool, String, u16, String), String> {
    let (is_https, default_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, 443u16, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, 80u16, r)
    } else {
        return Err(format!(
            "Stream Load requires http:// or https:// URL, got `{url}`"
        ));
    };
    let (raw_authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let authority = raw_authority
        .rsplit_once('@')
        .map_or(raw_authority, |(_, host_port)| host_port);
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
    Ok((is_https, host, port, path))
}
