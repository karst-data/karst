//! Pure-Rust MySQL v4.1+ wire protocol client for Apache Doris FE (`9030`),
//! supporting `CLIENT_SSL` TLS, `mysql_native_password`, `caching_sha2_password`,
//! `mysql_clear_password` (JWT over TLS), multi-packet framing, `COM_QUERY`, and `KILL QUERY`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use karst_net::crypto::sha256;
use karst_net::{StreamTransport, TlsConfig, TlsMode};

use crate::executor::{QueryResult, SqlExecutor};

const CLIENT_LONG_PASSWORD: u32 = 1;
const CLIENT_CONNECT_WITH_DB: u32 = 8;
const CLIENT_PROTOCOL_41: u32 = 512;
const CLIENT_SSL: u32 = 0x0000_0800;
const CLIENT_SECURE_CONNECTION: u32 = 32768;
const CLIENT_PLUGIN_AUTH: u32 = 1 << 19;
const CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA: u32 = 1 << 21;
const MAX_PACKET_LEN: usize = 0x00ff_ffff;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DorisAuthMethod {
    #[default]
    Auto,
    NativePassword,
    CachingSha2Password,
    ClearPasswordJwt,
}

impl DorisAuthMethod {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "native" | "mysql_native_password" => Ok(Self::NativePassword),
            "sha2" | "caching_sha2_password" => Ok(Self::CachingSha2Password),
            "jwt" | "clear" | "cleartext" | "mysql_clear_password" => Ok(Self::ClearPasswordJwt),
            other => Err(format!(
                "unsupported Doris auth method `{other}` (expected auto|native|sha2|jwt)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DorisMysqlConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: Option<String>,
    pub timeout_secs: u64,
    pub tls: TlsConfig,
    pub auth_method: DorisAuthMethod,
    pub session_vars: Vec<(String, String)>,
}

impl Default for DorisMysqlConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 9030,
            user: "root".to_string(),
            password: String::new(),
            database: None,
            timeout_secs: 30,
            tls: TlsConfig::default(),
            auth_method: DorisAuthMethod::Auto,
            session_vars: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub struct DorisMysqlExecutor {
    config: DorisMysqlConfig,
    stream: StreamTransport,
    connection_id: u32,
}

impl DorisMysqlExecutor {
    pub fn connect(config: DorisMysqlConfig) -> Result<Self, String> {
        let addr = format!("{}:{}", config.host, config.port);
        let mut tcp =
            TcpStream::connect(&addr).map_err(|e| format!("MySQL connect `{addr}` failed: {e}"))?;
        if config.timeout_secs > 0 {
            let dur = Duration::from_secs(config.timeout_secs);
            let _ = tcp.set_read_timeout(Some(dur));
            let _ = tcp.set_write_timeout(Some(dur));
        }

        let (_, greeting) = read_packet(&mut tcp)?;
        let handshake = parse_handshake_v10(&greeting)?;

        let (mut stream, mut next_seq) = if config.tls.mode != TlsMode::Disable {
            if (handshake.capabilities & CLIENT_SSL) != 0 {
                let ssl_req = build_ssl_request(&config);
                write_packet(&mut tcp, 1, &ssl_req)?;
                let tls_stream = StreamTransport::upgrade_tls(tcp, &config.host, &config.tls)?;
                (tls_stream, 2u8)
            } else if config.tls.mode == TlsMode::Prefer {
                (StreamTransport::plain(tcp), 1u8)
            } else {
                return Err(format!(
                    "Doris FE `{addr}` does not advertise CLIENT_SSL while tls_mode={}",
                    config.tls.mode.as_str()
                ));
            }
        } else {
            (StreamTransport::plain(tcp), 1u8)
        };

        let chosen_plugin = resolve_auth_plugin(&config, &handshake.auth_plugin);
        if chosen_plugin == "mysql_clear_password" && !stream.is_tls() {
            return Err(
                "Doris `mysql_clear_password` / JWT authentication requires TLS".to_string(),
            );
        }

        let auth_pkt = build_handshake_response_41(
            &config,
            &handshake.scramble,
            chosen_plugin,
            handshake.capabilities,
            stream.is_tls(),
        );
        write_packet(&mut stream, next_seq, &auth_pkt)?;

        let mut active_plugin = chosen_plugin.to_string();
        loop {
            let (srv_seq, auth_reply) = read_packet(&mut stream)?;
            next_seq = srv_seq.wrapping_add(1);
            let tag = *auth_reply
                .first()
                .ok_or_else(|| "empty MySQL auth reply packet".to_string())?;
            match tag {
                0x00 => break,
                0xFF => {
                    return Err(format!(
                        "MySQL auth error: {}",
                        parse_err_packet(&auth_reply)
                    ))
                }
                0x01 => match auth_reply.get(1).copied() {
                    Some(0x03) => {
                        // caching_sha2_password fast auth succeeded; expect trailing OK packet.
                        continue;
                    }
                    Some(0x04) => {
                        if !stream.is_tls() {
                            return Err(
                                "MySQL `caching_sha2_password` full authentication requires TLS"
                                    .to_string(),
                            );
                        }
                        let mut pw_pkt = config.password.as_bytes().to_vec();
                        pw_pkt.push(0);
                        write_packet(&mut stream, next_seq, &pw_pkt)?;
                    }
                    other => {
                        return Err(format!(
                            "unsupported MySQL AuthMoreData subtype `0x{:02x}`",
                            other.unwrap_or(0)
                        ))
                    }
                },
                0xFE => {
                    let (switched_plugin, switched_scramble) =
                        parse_auth_switch_request(&auth_reply)?;
                    if switched_plugin == "mysql_clear_password" && !stream.is_tls() {
                        return Err(
                            "Doris `mysql_clear_password` / JWT authentication requires TLS"
                                .to_string(),
                        );
                    }
                    let resp = build_auth_switch_response(
                        &switched_plugin,
                        &config.password,
                        &switched_scramble,
                    )?;
                    write_packet(&mut stream, next_seq, &resp)?;
                    active_plugin = switched_plugin;
                }
                other => {
                    return Err(format!(
                        "unexpected MySQL auth response byte `0x{other:02x}` (plugin `{active_plugin}`)"
                    ));
                }
            }
        }

        let mut exec = Self {
            config: config.clone(),
            stream,
            connection_id: handshake.connection_id,
        };
        for (k, v) in &config.session_vars {
            let key = k.trim();
            if key.is_empty() {
                continue;
            }
            let stmt = if v.parse::<i64>().is_ok()
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("false")
            {
                format!("SET {key} = {v}")
            } else {
                format!("SET {key} = '{}'", v.replace('\'', "''"))
            };
            let _ = exec.execute(&stmt)?;
        }
        Ok(exec)
    }
}

impl SqlExecutor for DorisMysqlExecutor {
    fn execute(&mut self, sql: &str) -> Result<QueryResult, String> {
        let mut cmd = Vec::with_capacity(1 + sql.len());
        cmd.push(0x03); // COM_QUERY
        cmd.extend_from_slice(sql.as_bytes());
        write_packet(&mut self.stream, 0, &cmd)?;

        let (_, first) = read_packet(&mut self.stream)?;
        let first_byte = *first
            .first()
            .ok_or_else(|| "empty MySQL COM_QUERY response packet".to_string())?;

        match first_byte {
            0x00 => {
                let mut pos = 1usize;
                let affected_rows = read_lenenc_int(&first, &mut pos).unwrap_or(0);
                Ok(QueryResult {
                    columns: Vec::new(),
                    rows: Vec::new(),
                    affected_rows,
                    connection_id: Some(self.connection_id),
                })
            }
            0xFF => Err(format!("MySQL query error: {}", parse_err_packet(&first))),
            _ => {
                let mut pos = 0usize;
                let col_count = read_lenenc_int(&first, &mut pos)
                    .ok_or_else(|| "malformed column count packet".to_string())?
                    as usize;

                let mut columns = Vec::with_capacity(col_count);
                for _ in 0..col_count {
                    let (_, col_pkt) = read_packet(&mut self.stream)?;
                    if col_pkt.first() == Some(&0xFF) {
                        return Err(format!(
                            "MySQL column error: {}",
                            parse_err_packet(&col_pkt)
                        ));
                    }
                    columns.push(parse_column_def_name(&col_pkt)?);
                }

                // Read intermediate EOF packet if server uses it; otherwise this packet is already
                // the first row (CLIENT_DEPRECATE_EOF).
                let mut rows = Vec::new();
                let (_, mut next_pkt) = read_packet(&mut self.stream)?;
                if is_eof_packet(&next_pkt) {
                    let (_, r) = read_packet(&mut self.stream)?;
                    next_pkt = r;
                }

                loop {
                    if is_eof_packet(&next_pkt) {
                        break;
                    }
                    if next_pkt.first() == Some(&0xFF) {
                        return Err(format!("MySQL row error: {}", parse_err_packet(&next_pkt)));
                    }
                    if next_pkt.first() == Some(&0x00) && next_pkt.len() < 9 && col_count == 0 {
                        break;
                    }
                    rows.push(parse_text_row(&next_pkt, col_count)?);
                    let (_, r) = read_packet(&mut self.stream)?;
                    next_pkt = r;
                }

                Ok(QueryResult {
                    columns,
                    rows,
                    affected_rows: 0,
                    connection_id: Some(self.connection_id),
                })
            }
        }
    }

    fn kill_query(&mut self, connection_id: u32) -> Result<(), String> {
        let mut ctrl = Self::connect(self.config.clone())?;
        let _ = ctrl.execute(&format!("KILL QUERY {connection_id}"))?;
        Ok(())
    }

    fn connection_id(&self) -> Option<u32> {
        Some(self.connection_id)
    }
}

struct HandshakeV10 {
    connection_id: u32,
    scramble: [u8; 20],
    capabilities: u32,
    auth_plugin: String,
}

fn parse_handshake_v10(pkt: &[u8]) -> Result<HandshakeV10, String> {
    if pkt.is_empty() || pkt[0] != 10 {
        return Err("expected MySQL HandshakeV10 packet".to_string());
    }
    let mut pos = 1usize;
    while pos < pkt.len() && pkt[pos] != 0 {
        pos += 1;
    }
    pos += 1; // NUL terminator of server_version
    if pos + 4 + 8 + 1 > pkt.len() {
        return Err("truncated MySQL HandshakeV10 header".to_string());
    }
    let connection_id = u32::from_le_bytes([pkt[pos], pkt[pos + 1], pkt[pos + 2], pkt[pos + 3]]);
    pos += 4;

    let mut scramble = [0u8; 20];
    scramble[..8].copy_from_slice(&pkt[pos..pos + 8]);
    pos += 8;
    pos += 1; // filler

    let mut capabilities = 0u32;
    if pos + 2 <= pkt.len() {
        capabilities |= u32::from(u16::from_le_bytes([pkt[pos], pkt[pos + 1]]));
        pos += 2; // caps lower
    }
    let mut auth_plugin = String::new();
    if pos + 1 + 2 + 2 + 1 + 10 <= pkt.len() {
        pos += 1 + 2; // charset + status
        let caps_upper = u32::from(u16::from_le_bytes([pkt[pos], pkt[pos + 1]]));
        capabilities |= caps_upper << 16;
        pos += 2;
        let auth_len = pkt[pos] as usize;
        pos += 1;
        pos += 10; // reserved
        let part2_total = auth_len.saturating_sub(8).max(13);
        let available = pkt.len().saturating_sub(pos);
        let consume = part2_total.min(available);
        let copy_len = consume.min(12);
        scramble[8..8 + copy_len].copy_from_slice(&pkt[pos..pos + copy_len]);
        pos += consume;

        if (capabilities & CLIENT_PLUGIN_AUTH) != 0 && pos < pkt.len() {
            let end = pkt[pos..]
                .iter()
                .position(|&b| b == 0)
                .map_or(pkt.len(), |rel| pos + rel);
            auth_plugin = String::from_utf8_lossy(&pkt[pos..end]).to_string();
        }
    }

    Ok(HandshakeV10 {
        connection_id,
        scramble,
        capabilities,
        auth_plugin,
    })
}

fn resolve_auth_plugin(cfg: &DorisMysqlConfig, server_plugin: &str) -> &'static str {
    match cfg.auth_method {
        DorisAuthMethod::NativePassword => "mysql_native_password",
        DorisAuthMethod::CachingSha2Password => "caching_sha2_password",
        DorisAuthMethod::ClearPasswordJwt => "mysql_clear_password",
        DorisAuthMethod::Auto => match server_plugin.trim() {
            "caching_sha2_password" => "caching_sha2_password",
            "mysql_clear_password" => "mysql_clear_password",
            _ => "mysql_native_password",
        },
    }
}

fn build_ssl_request(cfg: &DorisMysqlConfig) -> Vec<u8> {
    let mut caps = CLIENT_LONG_PASSWORD
        | CLIENT_PROTOCOL_41
        | CLIENT_SSL
        | CLIENT_SECURE_CONNECTION
        | CLIENT_PLUGIN_AUTH;
    if cfg.database.is_some() {
        caps |= CLIENT_CONNECT_WITH_DB;
    }
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(&caps.to_le_bytes());
    out.extend_from_slice(&(16u32 * 1024 * 1024).to_le_bytes());
    out.push(33); // utf8_general_ci
    out.extend_from_slice(&[0u8; 23]);
    out
}

fn build_handshake_response_41(
    cfg: &DorisMysqlConfig,
    scramble: &[u8; 20],
    plugin_name: &str,
    server_caps: u32,
    is_tls: bool,
) -> Vec<u8> {
    let auth_bytes = build_plugin_auth_payload(plugin_name, &cfg.password, scramble);
    let use_lenenc =
        auth_bytes.len() > 250 && (server_caps & CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA) != 0;

    let mut caps =
        CLIENT_LONG_PASSWORD | CLIENT_PROTOCOL_41 | CLIENT_SECURE_CONNECTION | CLIENT_PLUGIN_AUTH;
    if is_tls {
        caps |= CLIENT_SSL;
    }
    if cfg.database.is_some() {
        caps |= CLIENT_CONNECT_WITH_DB;
    }
    if use_lenenc {
        caps |= CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA;
    }

    let mut out = Vec::with_capacity(96 + auth_bytes.len());
    out.extend_from_slice(&caps.to_le_bytes());
    out.extend_from_slice(&(16u32 * 1024 * 1024).to_le_bytes());
    out.push(33); // utf8_general_ci
    out.extend_from_slice(&[0u8; 23]);

    out.extend_from_slice(cfg.user.as_bytes());
    out.push(0);

    if use_lenenc {
        push_lenenc_int(&mut out, auth_bytes.len() as u64);
        out.extend_from_slice(&auth_bytes);
    } else {
        out.push(u8::try_from(auth_bytes.len()).unwrap_or(255));
        out.extend_from_slice(&auth_bytes[..auth_bytes.len().min(255)]);
    }

    if let Some(db) = &cfg.database {
        out.extend_from_slice(db.as_bytes());
        out.push(0);
    }
    out.extend_from_slice(plugin_name.as_bytes());
    out.push(0);
    out
}

fn push_lenenc_int(out: &mut Vec<u8>, val: u64) {
    if val < 251 {
        out.push(val as u8);
    } else if val <= u64::from(u16::MAX) {
        out.push(0xFC);
        out.extend_from_slice(&(val as u16).to_le_bytes());
    } else if val <= 0x00ff_ffff {
        out.push(0xFD);
        out.push((val & 0xff) as u8);
        out.push(((val >> 8) & 0xff) as u8);
        out.push(((val >> 16) & 0xff) as u8);
    } else {
        out.push(0xFE);
        out.extend_from_slice(&val.to_le_bytes());
    }
}

fn build_plugin_auth_payload(plugin_name: &str, password: &str, scramble: &[u8; 20]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    match plugin_name {
        "caching_sha2_password" => caching_sha2_password_scramble(password, scramble).to_vec(),
        "mysql_clear_password" => {
            let mut v = password.as_bytes().to_vec();
            v.push(0);
            v
        }
        _ => mysql_native_password_scramble(password, scramble).to_vec(),
    }
}

fn parse_auth_switch_request(pkt: &[u8]) -> Result<(String, [u8; 20]), String> {
    let rest = pkt
        .get(1..)
        .ok_or_else(|| "truncated MySQL AuthSwitchRequest".to_string())?;
    let nul_pos = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| "AuthSwitchRequest missing plugin NUL terminator".to_string())?;
    let plugin = String::from_utf8_lossy(&rest[..nul_pos]).to_string();
    let raw_scramble = rest.get(nul_pos + 1..).unwrap_or(&[]);
    let trimmed = raw_scramble.strip_suffix(&[0]).unwrap_or(raw_scramble);
    let mut scramble = [0u8; 20];
    let copy_len = trimmed.len().min(20);
    scramble[..copy_len].copy_from_slice(&trimmed[..copy_len]);
    Ok((plugin, scramble))
}

fn build_auth_switch_response(
    plugin_name: &str,
    password: &str,
    scramble: &[u8; 20],
) -> Result<Vec<u8>, String> {
    match plugin_name {
        "mysql_native_password" | "caching_sha2_password" | "mysql_clear_password" => {
            Ok(build_plugin_auth_payload(plugin_name, password, scramble))
        }
        other => Err(format!("unsupported MySQL auth switch plugin `{other}`")),
    }
}

fn parse_column_def_name(pkt: &[u8]) -> Result<String, String> {
    let mut pos = 0usize;
    // catalog, schema, table, org_table, name, org_name
    for idx in 0..5 {
        let s = read_lenenc_str(pkt, &mut pos)
            .ok_or_else(|| format!("malformed MySQL ColumnDefinition41 at field {idx}"))?;
        if idx == 4 {
            return Ok(s);
        }
    }
    Err("missing column name in MySQL ColumnDefinition41".to_string())
}

fn parse_text_row(pkt: &[u8], col_count: usize) -> Result<Vec<Option<String>>, String> {
    let mut pos = 0usize;
    let mut row = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        if pkt.get(pos) == Some(&0xFB) {
            pos += 1;
            row.push(None);
        } else {
            let val = read_lenenc_str(pkt, &mut pos)
                .ok_or_else(|| "malformed text result-set row".to_string())?;
            row.push(Some(val));
        }
    }
    Ok(row)
}

fn is_eof_packet(pkt: &[u8]) -> bool {
    pkt.first() == Some(&0xFE) && pkt.len() < 9
}

fn parse_err_packet(pkt: &[u8]) -> String {
    if pkt.len() < 3 {
        return "unknown MySQL error".to_string();
    }
    let code = u16::from_le_bytes([pkt[1], pkt[2]]);
    let msg_start = if pkt.get(3) == Some(&b'#') && pkt.len() >= 9 {
        9
    } else {
        3
    };
    let msg = String::from_utf8_lossy(&pkt[msg_start..]);
    format!("[{code}] {msg}")
}

fn read_packet(stream: &mut impl Read) -> Result<(u8, Vec<u8>), String> {
    let mut full = Vec::new();
    let mut last_seq;
    loop {
        let mut header = [0u8; 4];
        stream
            .read_exact(&mut header)
            .map_err(|e| format!("MySQL read packet header failed: {e}"))?;
        let len = (header[0] as usize) | ((header[1] as usize) << 8) | ((header[2] as usize) << 16);
        last_seq = header[3];
        if len > 0 {
            let start = full.len();
            full.resize(start + len, 0);
            stream
                .read_exact(&mut full[start..])
                .map_err(|e| format!("MySQL read packet payload failed: {e}"))?;
        }
        if len < MAX_PACKET_LEN {
            break;
        }
    }
    Ok((last_seq, full))
}

fn write_packet(stream: &mut impl Write, seq: u8, payload: &[u8]) -> Result<(), String> {
    let mut cur_seq = seq;
    let mut offset = 0usize;
    loop {
        let remaining = payload.len() - offset;
        let chunk_len = remaining.min(MAX_PACKET_LEN);
        let header = [
            (chunk_len & 0xff) as u8,
            ((chunk_len >> 8) & 0xff) as u8,
            ((chunk_len >> 16) & 0xff) as u8,
            cur_seq,
        ];
        stream
            .write_all(&header)
            .map_err(|e| format!("MySQL write packet header failed: {e}"))?;
        if chunk_len > 0 {
            stream
                .write_all(&payload[offset..offset + chunk_len])
                .map_err(|e| format!("MySQL write packet payload failed: {e}"))?;
        }
        offset += chunk_len;
        cur_seq = cur_seq.wrapping_add(1);
        if chunk_len < MAX_PACKET_LEN {
            break;
        }
    }
    stream
        .flush()
        .map_err(|e| format!("MySQL flush failed: {e}"))?;
    Ok(())
}

fn read_lenenc_int(data: &[u8], pos: &mut usize) -> Option<u64> {
    let first = *data.get(*pos)?;
    *pos += 1;
    match first {
        0..=0xFA => Some(u64::from(first)),
        0xFC => {
            let b = data.get(*pos..*pos + 2)?;
            *pos += 2;
            Some(u64::from(u16::from_le_bytes([b[0], b[1]])))
        }
        0xFD => {
            let b = data.get(*pos..*pos + 3)?;
            *pos += 3;
            Some(u64::from(b[0]) | (u64::from(b[1]) << 8) | (u64::from(b[2]) << 16))
        }
        0xFE => {
            let b = data.get(*pos..*pos + 8)?;
            *pos += 8;
            Some(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        }
        _ => None,
    }
}

fn read_lenenc_str(data: &[u8], pos: &mut usize) -> Option<String> {
    let len = read_lenenc_int(data, pos)? as usize;
    let slice = data.get(*pos..*pos + len)?;
    *pos += len;
    Some(String::from_utf8_lossy(slice).to_string())
}

/// Compute `caching_sha2_password` scramble:
/// `SHA256(password) XOR SHA256(SHA256(SHA256(password)) || scramble)`.
#[must_use]
pub fn caching_sha2_password_scramble(password: &str, scramble: &[u8; 20]) -> [u8; 32] {
    let stage1 = sha256(password.as_bytes());
    let stage2 = sha256(&stage1);
    let mut input = [0u8; 52];
    input[..32].copy_from_slice(&stage2);
    input[32..].copy_from_slice(scramble);
    let crypt = sha256(&input);
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = stage1[i] ^ crypt[i];
    }
    out
}

/// Compute `mysql_native_password` scramble: `SHA1(password) XOR SHA1(scramble || SHA1(SHA1(password)))`.
#[must_use]
pub fn mysql_native_password_scramble(password: &str, scramble: &[u8; 20]) -> [u8; 20] {
    let stage1 = sha1(password.as_bytes());
    let stage2 = sha1(&stage1);
    let mut input = [0u8; 40];
    input[..20].copy_from_slice(scramble);
    input[20..].copy_from_slice(&stage2);
    let crypt = sha1(&input);
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = stage1[i] ^ crypt[i];
    }
    out
}

/// Pure-Rust FIPS 180-4 SHA-1 digest.
#[must_use]
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let (chunks, _) = msg.as_chunks::<64>();
    for chunk in chunks {
        let mut w = [0u32; 80];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut digest = [0u8; 20];
    for (i, val) in h.iter().enumerate() {
        digest[i * 4..i * 4 + 4].copy_from_slice(&val.to_be_bytes());
    }
    digest
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{read_packet, write_packet, MAX_PACKET_LEN};

    #[test]
    fn multi_packet_write_and_read_round_trips_exact_and_overflow_sizes() {
        for size in [0usize, 17, MAX_PACKET_LEN, MAX_PACKET_LEN + 42] {
            let payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut wire = Vec::new();
            write_packet(&mut wire, 3, &payload).unwrap();
            let mut cursor = Cursor::new(wire);
            let (_, decoded) = read_packet(&mut cursor).unwrap();
            assert_eq!(decoded, payload);
        }
    }
}
