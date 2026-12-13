//! Pure-Rust PostgreSQL wire protocol v3.0 client (`SSLRequest` TLS + `SCRAM-SHA-256`/MD5/cleartext auth + Simple Query).

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use karst_net::crypto::{
    base64_decode, base64_encode, constant_time_eq, hmac_sha256, pbkdf2_hmac_sha256,
    random_nonce_base64, sha256,
};
use karst_net::{StreamTransport, TlsConfig, TlsMode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
    pub timeout_secs: u64,
    pub tls: TlsConfig,
}

impl Default for PgConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 5432,
            user: "postgres".to_string(),
            password: String::new(),
            database: "karst".to_string(),
            timeout_secs: 30,
            tls: TlsConfig::default(),
        }
    }
}

impl PgConfig {
    /// Parse a PostgreSQL connection URL:
    /// `postgres[ql]://[user[:password]@]host[:port][/database][?connect_timeout=N]`.
    pub fn from_url(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("postgres://")
            .or_else(|| url.strip_prefix("postgresql://"))
            .ok_or_else(|| {
                "Postgres URL must start with `postgres://` or `postgresql://`".to_string()
            })?;

        let (before_query, query_opt) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let (authority, db_part) = match before_query.split_once('/') {
            Some((auth, db)) => (auth, Some(db)),
            None => (before_query, None),
        };

        let mut cfg = Self::default();
        if let Some(db) = db_part {
            if !db.is_empty() {
                cfg.database = percent_decode(db)?;
            }
        }

        let host_port = if let Some((userinfo, hp)) = authority.rsplit_once('@') {
            let (u, p) = match userinfo.split_once(':') {
                Some((u, p)) => (u, Some(p)),
                None => (userinfo, None),
            };
            if !u.is_empty() {
                cfg.user = percent_decode(u)?;
            }
            if let Some(pw) = p {
                cfg.password = percent_decode(pw)?;
            }
            hp
        } else {
            authority
        };

        let (host, port_opt) = if let Some(after_bracket) = host_port.strip_prefix('[') {
            let (h, rem) = after_bracket
                .split_once(']')
                .ok_or_else(|| "invalid IPv6 host in Postgres URL".to_string())?;
            let port_part = if let Some(p) = rem.strip_prefix(':') {
                Some(p)
            } else if rem.is_empty() {
                None
            } else {
                return Err(format!("invalid host/port in Postgres URL `{host_port}`"));
            };
            (h, port_part)
        } else {
            match host_port.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (host_port, None),
            }
        };

        if host.is_empty() {
            return Err("Postgres URL missing host".to_string());
        }
        cfg.host = host.to_string();

        if let Some(port_str) = port_opt {
            if port_str.is_empty() {
                return Err("Postgres URL has empty port".to_string());
            }
            cfg.port = port_str
                .parse::<u16>()
                .map_err(|_| format!("invalid Postgres port `{port_str}`"))?;
        }

        if let Some(query) = query_opt {
            for pair in query.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                let decoded_val = percent_decode(v)?;
                match k {
                    "connect_timeout" => {
                        cfg.timeout_secs = decoded_val.parse::<u64>().map_err(|_| {
                            format!("invalid `connect_timeout` value `{decoded_val}`")
                        })?;
                    }
                    "sslmode" => {
                        cfg.tls.mode = TlsMode::parse(&decoded_val)?;
                    }
                    "sslrootcert" if !decoded_val.is_empty() => {
                        cfg.tls.ca_cert_path = Some(decoded_val);
                    }
                    "sslcert" if !decoded_val.is_empty() => {
                        cfg.tls.client_cert_path = Some(decoded_val);
                    }
                    "sslkey" if !decoded_val.is_empty() => {
                        cfg.tls.client_key_path = Some(decoded_val);
                    }
                    "sslservername" if !decoded_val.is_empty() => {
                        cfg.tls.server_name = Some(decoded_val);
                    }
                    _ => {}
                }
            }
        }

        Ok(cfg)
    }
}

fn percent_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!("incomplete percent-encoding in `{input}`"));
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| format!("invalid UTF-8 escape in `{input}`"))?;
            let val = u8::from_str_radix(hex, 16)
                .map_err(|_| format!("invalid percent-encoding `%{hex}` in `{input}`"))?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| format!("decoded Postgres URL field is not UTF-8: `{input}`"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PgQueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

#[derive(Debug)]
pub struct PgConn {
    stream: StreamTransport,
}

struct ScramState {
    client_nonce: String,
    client_first_bare: String,
    expected_server_sig: Option<[u8; 32]>,
    verified_final: bool,
}

impl PgConn {
    pub fn connect(cfg: &PgConfig) -> Result<Self, String> {
        let addr = format!("{}:{}", cfg.host, cfg.port);
        let mut tcp = TcpStream::connect(&addr)
            .map_err(|e| format!("Postgres connect `{addr}` failed: {e}"))?;
        if cfg.timeout_secs > 0 {
            let dur = Duration::from_secs(cfg.timeout_secs);
            let _ = tcp.set_read_timeout(Some(dur));
            let _ = tcp.set_write_timeout(Some(dur));
        }

        let mut stream = if cfg.tls.mode != TlsMode::Disable {
            let mut ssl_req = [0u8; 8];
            ssl_req[..4].copy_from_slice(&8i32.to_be_bytes());
            ssl_req[4..8].copy_from_slice(&80_877_103i32.to_be_bytes());
            tcp.write_all(&ssl_req)
                .map_err(|e| format!("Postgres write SSLRequest failed: {e}"))?;
            let _ = tcp.flush();

            let mut reply = [0u8; 1];
            tcp.read_exact(&mut reply)
                .map_err(|e| format!("Postgres read SSLRequest response failed: {e}"))?;
            match reply[0] {
                b'S' => StreamTransport::upgrade_tls(tcp, &cfg.host, &cfg.tls)?,
                b'N' => {
                    if cfg.tls.mode == TlsMode::Prefer {
                        StreamTransport::plain(tcp)
                    } else {
                        return Err(format!(
                            "Postgres server rejected SSLRequest while sslmode={}",
                            cfg.tls.mode.as_str()
                        ));
                    }
                }
                other => {
                    return Err(format!(
                        "unexpected Postgres SSLRequest reply byte `0x{other:02x}`"
                    ))
                }
            }
        } else {
            StreamTransport::plain(tcp)
        };

        let startup = build_startup_message(&cfg.user, &cfg.database);
        stream
            .write_all(&startup)
            .map_err(|e| format!("Postgres write startup failed: {e}"))?;
        let _ = stream.flush();

        let mut scram: Option<ScramState> = None;

        loop {
            let (tag, payload) = read_backend_msg(&mut stream)?;
            match tag {
                b'R' => {
                    if payload.len() < 4 {
                        return Err("truncated Postgres Authentication message".to_string());
                    }
                    let auth_code =
                        i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    match auth_code {
                        0 => {
                            if let Some(ref st) = scram {
                                if !st.verified_final {
                                    return Err(
                                        "Postgres returned AuthenticationOk before SCRAM server signature verification"
                                            .to_string(),
                                    );
                                }
                            }
                        }
                        3 => send_password_msg(&mut stream, cfg.password.as_bytes())?,
                        5 => {
                            if payload.len() < 8 {
                                return Err("truncated Postgres MD5 salt".to_string());
                            }
                            let mut first_input =
                                Vec::with_capacity(cfg.password.len() + cfg.user.len());
                            first_input.extend_from_slice(cfg.password.as_bytes());
                            first_input.extend_from_slice(cfg.user.as_bytes());
                            let first_hex = md5_hex(&first_input);

                            let mut second_input = Vec::with_capacity(36);
                            second_input.extend_from_slice(first_hex.as_bytes());
                            second_input.extend_from_slice(&payload[4..8]);
                            let auth_str = format!("md5{}", md5_hex(&second_input));
                            send_password_msg(&mut stream, auth_str.as_bytes())?;
                        }
                        10 => {
                            let mechs = parse_sasl_mechanisms(&payload[4..])?;
                            if !mechs.iter().any(|m| m == "SCRAM-SHA-256") {
                                return Err(format!(
                                    "Postgres server does not offer SCRAM-SHA-256 (offered: {})",
                                    mechs.join(", ")
                                ));
                            }
                            let client_nonce = random_nonce_base64(18);
                            let client_first_bare = format!("n=,r={client_nonce}");
                            let client_first = format!("n,,{client_first_bare}");
                            send_sasl_initial_response(
                                &mut stream,
                                "SCRAM-SHA-256",
                                client_first.as_bytes(),
                            )?;
                            scram = Some(ScramState {
                                client_nonce,
                                client_first_bare,
                                expected_server_sig: None,
                                verified_final: false,
                            });
                        }
                        11 => {
                            let st = scram.as_mut().ok_or_else(|| {
                                "unexpected AuthenticationSASLContinue without SASL start"
                                    .to_string()
                            })?;
                            let server_first =
                                std::str::from_utf8(&payload[4..]).map_err(|_| {
                                    "non-UTF-8 SCRAM-SHA-256 server-first-message".to_string()
                                })?;
                            let (client_final, server_sig) = build_scram_client_final(
                                &cfg.password,
                                &st.client_nonce,
                                &st.client_first_bare,
                                server_first,
                            )?;
                            st.expected_server_sig = Some(server_sig);
                            send_sasl_response(&mut stream, client_final.as_bytes())?;
                        }
                        12 => {
                            let st = scram.as_mut().ok_or_else(|| {
                                "unexpected AuthenticationSASLFinal without SASL start".to_string()
                            })?;
                            let expected = st.expected_server_sig.ok_or_else(|| {
                                "unexpected AuthenticationSASLFinal before server-first exchange"
                                    .to_string()
                            })?;
                            let server_final =
                                std::str::from_utf8(&payload[4..]).map_err(|_| {
                                    "non-UTF-8 SCRAM-SHA-256 server-final-message".to_string()
                                })?;
                            verify_scram_server_final(server_final, &expected)?;
                            st.verified_final = true;
                        }
                        other => {
                            return Err(format!("unsupported Postgres auth method {other}"));
                        }
                    }
                }
                b'S' | b'K' | b'N' => {}
                b'E' => return Err(parse_error_response(&payload)),
                b'Z' => break,
                other => {
                    return Err(format!(
                        "unexpected Postgres startup response tag `{}`",
                        other as char
                    ))
                }
            }
        }

        Ok(Self { stream })
    }

    pub fn exec(&mut self, sql: &str) -> Result<(), String> {
        let _ = self.query(sql)?;
        Ok(())
    }

    pub fn query(&mut self, sql: &str) -> Result<PgQueryResult, String> {
        let len = i32::try_from(4 + sql.len() + 1)
            .map_err(|_| "Postgres SQL query exceeds 2 GiB limit".to_string())?;
        let mut msg = Vec::with_capacity(1 + len as usize);
        msg.push(b'Q');
        msg.extend_from_slice(&len.to_be_bytes());
        msg.extend_from_slice(sql.as_bytes());
        msg.push(0);

        self.stream
            .write_all(&msg)
            .map_err(|e| format!("Postgres write query failed: {e}"))?;
        let _ = self.stream.flush();

        let mut columns = Vec::new();
        let mut rows = Vec::new();
        let mut query_err: Option<String> = None;

        loop {
            let (tag, payload) = read_backend_msg(&mut self.stream)?;
            match tag {
                b'T' => columns = parse_row_description(&payload)?,
                b'D' => rows.push(parse_data_row(&payload)?),
                b'E' => query_err = Some(parse_error_response(&payload)),
                b'C' | b'I' | b'N' | b'S' | b'n' => {}
                b'Z' => break,
                _ => {}
            }
        }

        if let Some(err) = query_err {
            return Err(err);
        }
        Ok(PgQueryResult { columns, rows })
    }
}

/// Escape and quote a Rust `&str` as a PostgreSQL string literal (`'...'`).
#[must_use]
pub fn pg_quote_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[must_use]
pub fn pg_opt_str(v: Option<&str>) -> String {
    match v {
        Some(s) => pg_quote_str(s),
        None => "NULL".to_string(),
    }
}

#[must_use]
pub fn pg_opt_i64(v: Option<i64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "NULL".to_string(),
    }
}

fn build_startup_message(user: &str, database: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&196_608i32.to_be_bytes()); // protocol 3.0
    body.extend_from_slice(b"user\0");
    body.extend_from_slice(user.as_bytes());
    body.push(0);
    body.extend_from_slice(b"database\0");
    body.extend_from_slice(database.as_bytes());
    body.push(0);
    body.push(0);

    let total_len = (4 + body.len()) as i32;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&body);
    out
}

fn send_password_msg(stream: &mut impl Write, password: &[u8]) -> Result<(), String> {
    let len = (4 + password.len() + 1) as i32;
    let mut msg = Vec::with_capacity(1 + len as usize);
    msg.push(b'p');
    msg.extend_from_slice(&len.to_be_bytes());
    msg.extend_from_slice(password);
    msg.push(0);
    stream
        .write_all(&msg)
        .map_err(|e| format!("Postgres write password failed: {e}"))?;
    let _ = stream.flush();
    Ok(())
}

fn send_sasl_initial_response(
    stream: &mut impl Write,
    mechanism: &str,
    initial_response: &[u8],
) -> Result<(), String> {
    let body_len = mechanism.len() + 1 + 4 + initial_response.len();
    let len = i32::try_from(4 + body_len)
        .map_err(|_| "SASLInitialResponse exceeds Postgres message size".to_string())?;
    let resp_len = i32::try_from(initial_response.len())
        .map_err(|_| "SASLInitialResponse payload too large".to_string())?;
    let mut msg = Vec::with_capacity(1 + len as usize);
    msg.push(b'p');
    msg.extend_from_slice(&len.to_be_bytes());
    msg.extend_from_slice(mechanism.as_bytes());
    msg.push(0);
    msg.extend_from_slice(&resp_len.to_be_bytes());
    msg.extend_from_slice(initial_response);
    stream
        .write_all(&msg)
        .map_err(|e| format!("Postgres write SASLInitialResponse failed: {e}"))?;
    let _ = stream.flush();
    Ok(())
}

fn send_sasl_response(stream: &mut impl Write, data: &[u8]) -> Result<(), String> {
    let len = i32::try_from(4 + data.len())
        .map_err(|_| "SASLResponse exceeds Postgres message size".to_string())?;
    let mut msg = Vec::with_capacity(1 + len as usize);
    msg.push(b'p');
    msg.extend_from_slice(&len.to_be_bytes());
    msg.extend_from_slice(data);
    stream
        .write_all(&msg)
        .map_err(|e| format!("Postgres write SASLResponse failed: {e}"))?;
    let _ = stream.flush();
    Ok(())
}

fn parse_sasl_mechanisms(raw: &[u8]) -> Result<Vec<String>, String> {
    let mut mechs = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        if raw[pos] == 0 {
            break;
        }
        let start = pos;
        while pos < raw.len() && raw[pos] != 0 {
            pos += 1;
        }
        if pos >= raw.len() {
            return Err("unterminated SASL mechanism name".to_string());
        }
        let name = std::str::from_utf8(&raw[start..pos])
            .map_err(|_| "non-UTF-8 SASL mechanism name".to_string())?;
        mechs.push(name.to_string());
        pos += 1;
    }
    Ok(mechs)
}

fn build_scram_client_final(
    password: &str,
    client_nonce: &str,
    client_first_bare: &str,
    server_first: &str,
) -> Result<(String, [u8; 32]), String> {
    let mut server_nonce: Option<&str> = None;
    let mut salt_b64: Option<&str> = None;
    let mut iterations: Option<u32> = None;

    for part in server_first.split(',') {
        if let Some(v) = part.strip_prefix("r=") {
            server_nonce = Some(v);
        } else if let Some(v) = part.strip_prefix("s=") {
            salt_b64 = Some(v);
        } else if let Some(v) = part.strip_prefix("i=") {
            let iter = v
                .parse::<u32>()
                .map_err(|_| format!("invalid SCRAM iteration count `{v}`"))?;
            if iter == 0 {
                return Err("SCRAM iteration count must be >= 1".to_string());
            }
            iterations = Some(iter);
        }
    }

    let server_nonce =
        server_nonce.ok_or_else(|| "SCRAM server-first missing `r=` nonce".to_string())?;
    if !server_nonce.starts_with(client_nonce) || server_nonce.len() <= client_nonce.len() {
        return Err("SCRAM server nonce does not extend client nonce".to_string());
    }
    let salt_b64 = salt_b64.ok_or_else(|| "SCRAM server-first missing `s=` salt".to_string())?;
    let salt = base64_decode(salt_b64)
        .map_err(|e| format!("invalid SCRAM base64 salt `{salt_b64}`: {e}"))?;
    let iterations =
        iterations.ok_or_else(|| "SCRAM server-first missing `i=` iteration count".to_string())?;

    let salted_password = pbkdf2_hmac_sha256(password.as_bytes(), &salt, iterations);
    let client_key = hmac_sha256(&salted_password, b"Client Key");
    let stored_key = sha256(&client_key);

    let client_final_without_proof = format!("c=biws,r={server_nonce}");
    let auth_message = format!("{client_first_bare},{server_first},{client_final_without_proof}");
    let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
    let mut client_proof = [0u8; 32];
    for i in 0..32 {
        client_proof[i] = client_key[i] ^ client_signature[i];
    }

    let server_key = hmac_sha256(&salted_password, b"Server Key");
    let expected_server_sig = hmac_sha256(&server_key, auth_message.as_bytes());
    let client_final = format!(
        "{client_final_without_proof},p={}",
        base64_encode(&client_proof)
    );
    Ok((client_final, expected_server_sig))
}

fn verify_scram_server_final(server_final: &str, expected_sig: &[u8; 32]) -> Result<(), String> {
    let mut verifier_b64: Option<&str> = None;
    for part in server_final.split(',') {
        if let Some(err) = part.strip_prefix("e=") {
            return Err(format!("SCRAM server rejected authentication: {err}"));
        }
        if let Some(v) = part.strip_prefix("v=") {
            verifier_b64 = Some(v);
        }
    }
    let verifier_b64 =
        verifier_b64.ok_or_else(|| "SCRAM server-final missing `v=` signature".to_string())?;
    let server_sig = base64_decode(verifier_b64)
        .map_err(|e| format!("invalid SCRAM server signature base64: {e}"))?;
    if !constant_time_eq(&server_sig, expected_sig) {
        return Err("SCRAM-SHA-256 server signature verification failed".to_string());
    }
    Ok(())
}

fn read_backend_msg(stream: &mut impl Read) -> Result<(u8, Vec<u8>), String> {
    let mut hdr = [0u8; 5];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("Postgres read header failed: {e}"))?;
    let tag = hdr[0];
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    if len < 4 {
        return Err(format!("invalid Postgres message length {len}"));
    }
    let payload_len = (len - 4) as usize;
    let mut payload = vec![0u8; payload_len];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("Postgres read payload failed: {e}"))?;
    Ok((tag, payload))
}

fn parse_row_description(payload: &[u8]) -> Result<Vec<String>, String> {
    if payload.len() < 2 {
        return Err("truncated Postgres RowDescription".to_string());
    }
    let count = i16::from_be_bytes([payload[0], payload[1]]) as usize;
    let mut pos = 2usize;
    let mut cols = Vec::with_capacity(count);
    for _ in 0..count {
        let start = pos;
        while pos < payload.len() && payload[pos] != 0 {
            pos += 1;
        }
        let name = String::from_utf8_lossy(&payload[start..pos]).to_string();
        pos += 1; // NUL
        if pos + 18 > payload.len() {
            return Err("truncated Postgres column metadata".to_string());
        }
        pos += 18;
        cols.push(name);
    }
    Ok(cols)
}

fn parse_data_row(payload: &[u8]) -> Result<Vec<Option<String>>, String> {
    if payload.len() < 2 {
        return Err("truncated Postgres DataRow".to_string());
    }
    let count = i16::from_be_bytes([payload[0], payload[1]]) as usize;
    let mut pos = 2usize;
    let mut row = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 4 > payload.len() {
            return Err("truncated Postgres column length".to_string());
        }
        let len = i32::from_be_bytes([
            payload[pos],
            payload[pos + 1],
            payload[pos + 2],
            payload[pos + 3],
        ]);
        pos += 4;
        if len < 0 {
            row.push(None);
        } else {
            let ulen = len as usize;
            let end = pos + ulen;
            if end > payload.len() {
                return Err("truncated Postgres column value".to_string());
            }
            row.push(Some(
                String::from_utf8_lossy(&payload[pos..end]).to_string(),
            ));
            pos = end;
        }
    }
    Ok(row)
}

fn parse_error_response(payload: &[u8]) -> String {
    let mut pos = 0usize;
    let mut code = None;
    let mut msg = None;
    while pos < payload.len() {
        let code_tag = payload[pos];
        pos += 1;
        if code_tag == 0 {
            break;
        }
        let start = pos;
        while pos < payload.len() && payload[pos] != 0 {
            pos += 1;
        }
        let val = String::from_utf8_lossy(&payload[start..pos]).to_string();
        pos += 1;
        match code_tag {
            b'C' => code = Some(val),
            b'M' => msg = Some(val),
            _ => {}
        }
    }
    match (code, msg) {
        (Some(c), Some(m)) => format!("Postgres error [{c}]: {m}"),
        (_, Some(m)) => format!("Postgres error: {m}"),
        _ => "unknown Postgres error".to_string(),
    }
}

/// Pure-Rust RFC 1321 MD5 digest formatted as lowercase 32-char hex (for `AuthenticationMD5Password`).
#[must_use]
pub fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    let (chunks, _) = msg.as_chunks::<64>();
    for chunk in chunks {
        let mut m = [0u32; 16];
        for (i, w) in chunk.as_chunks::<4>().0.iter().enumerate() {
            m[i] = u32::from_le_bytes(*w);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = String::with_capacity(32);
    for word in [a0, b0, c0, d0] {
        for byte in word.to_le_bytes() {
            let _ = write!(out, "{byte:02x}");
        }
    }
    out
}
