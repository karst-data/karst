//! Pure-Rust MySQL v4.1+ wire protocol client for Apache Doris FE (`9030`),
//! supporting `mysql_native_password`, `COM_QUERY`, result-set decoding, and `KILL QUERY`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::executor::{QueryResult, SqlExecutor};

const CLIENT_LONG_PASSWORD: u32 = 1;
const CLIENT_CONNECT_WITH_DB: u32 = 8;
const CLIENT_PROTOCOL_41: u32 = 512;
const CLIENT_SECURE_CONNECTION: u32 = 32768;
const CLIENT_PLUGIN_AUTH: u32 = 1 << 19;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DorisMysqlConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: Option<String>,
    pub timeout_secs: u64,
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
        }
    }
}

#[derive(Debug)]
pub struct DorisMysqlExecutor {
    config: DorisMysqlConfig,
    stream: TcpStream,
    connection_id: u32,
}

impl DorisMysqlExecutor {
    pub fn connect(config: DorisMysqlConfig) -> Result<Self, String> {
        let addr = format!("{}:{}", config.host, config.port);
        let mut stream =
            TcpStream::connect(&addr).map_err(|e| format!("MySQL connect `{addr}` failed: {e}"))?;
        if config.timeout_secs > 0 {
            let dur = Duration::from_secs(config.timeout_secs);
            let _ = stream.set_read_timeout(Some(dur));
            let _ = stream.set_write_timeout(Some(dur));
        }

        let (_, greeting) = read_packet(&mut stream)?;
        let handshake = parse_handshake_v10(&greeting)?;

        let auth_pkt = build_handshake_response_41(&config, &handshake.scramble);
        write_packet(&mut stream, 1, &auth_pkt)?;

        let (_, auth_reply) = read_packet(&mut stream)?;
        if auth_reply.first() == Some(&0xFF) {
            return Err(format!(
                "MySQL auth error: {}",
                parse_err_packet(&auth_reply)
            ));
        }
        if auth_reply.first() == Some(&0xFE) {
            // AuthSwitchRequest fallback: respond with scrambled password for mysql_native_password
            let auth_resp = if config.password.is_empty() {
                Vec::new()
            } else {
                mysql_native_password_scramble(&config.password, &handshake.scramble).to_vec()
            };
            write_packet(&mut stream, 3, &auth_resp)?;
            let (_, switch_reply) = read_packet(&mut stream)?;
            if switch_reply.first() != Some(&0x00) {
                return Err(format!(
                    "MySQL auth switch failed: {}",
                    parse_err_packet(&switch_reply)
                ));
            }
        }

        Ok(Self {
            config,
            stream,
            connection_id: handshake.connection_id,
        })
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

    if pos + 2 <= pkt.len() {
        pos += 2; // caps lower
    }
    if pos + 1 + 2 + 2 + 1 + 10 <= pkt.len() {
        pos += 1 + 2 + 2; // charset + status + caps upper
        let auth_len = pkt[pos] as usize;
        pos += 1;
        pos += 10; // reserved
        let part2_total = auth_len.saturating_sub(8).max(13);
        let available = pkt.len().saturating_sub(pos);
        let copy_len = part2_total.min(available).min(12);
        scramble[8..8 + copy_len].copy_from_slice(&pkt[pos..pos + copy_len]);
    }

    Ok(HandshakeV10 {
        connection_id,
        scramble,
    })
}

fn build_handshake_response_41(cfg: &DorisMysqlConfig, scramble: &[u8; 20]) -> Vec<u8> {
    let mut caps =
        CLIENT_LONG_PASSWORD | CLIENT_PROTOCOL_41 | CLIENT_SECURE_CONNECTION | CLIENT_PLUGIN_AUTH;
    if cfg.database.is_some() {
        caps |= CLIENT_CONNECT_WITH_DB;
    }

    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&caps.to_le_bytes());
    out.extend_from_slice(&(16u32 * 1024 * 1024).to_le_bytes());
    out.push(33); // utf8_general_ci
    out.extend_from_slice(&[0u8; 23]);

    out.extend_from_slice(cfg.user.as_bytes());
    out.push(0);

    if cfg.password.is_empty() {
        out.push(0);
    } else {
        let token = mysql_native_password_scramble(&cfg.password, scramble);
        out.push(20);
        out.extend_from_slice(&token);
    }

    if let Some(db) = &cfg.database {
        out.extend_from_slice(db.as_bytes());
        out.push(0);
    }
    out.extend_from_slice(b"mysql_native_password");
    out.push(0);
    out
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

fn read_packet(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), String> {
    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .map_err(|e| format!("MySQL read packet header failed: {e}"))?;
    let len = (header[0] as usize) | ((header[1] as usize) << 8) | ((header[2] as usize) << 16);
    let seq = header[3];
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .map_err(|e| format!("MySQL read packet payload failed: {e}"))?;
    Ok((seq, payload))
}

fn write_packet(stream: &mut impl Write, seq: u8, payload: &[u8]) -> Result<(), String> {
    let len = payload.len();
    let header = [
        (len & 0xff) as u8,
        ((len >> 8) & 0xff) as u8,
        ((len >> 16) & 0xff) as u8,
        seq,
    ];
    stream
        .write_all(&header)
        .map_err(|e| format!("MySQL write packet header failed: {e}"))?;
    stream
        .write_all(payload)
        .map_err(|e| format!("MySQL write packet payload failed: {e}"))?;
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
