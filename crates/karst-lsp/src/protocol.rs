//! JSON-RPC 2.0 stdio transport framing, URI path mapping, and UTF-16 LSP coordinates.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use karst_catalog_gravitino::JsonValue;
use karst_syntax::Span;

#[must_use]
pub fn json_obj(entries: Vec<(&str, JsonValue)>) -> JsonValue {
    let mut map = BTreeMap::new();
    for (k, v) in entries {
        map.insert(k.to_string(), v);
    }
    JsonValue::Object(map)
}

#[must_use]
pub fn json_arr(items: Vec<JsonValue>) -> JsonValue {
    JsonValue::Array(items)
}

#[must_use]
pub fn json_str(s: impl Into<String>) -> JsonValue {
    JsonValue::String(s.into())
}

#[must_use]
pub fn json_int(n: i64) -> JsonValue {
    JsonValue::Int(n)
}

#[must_use]
pub fn json_bool(b: bool) -> JsonValue {
    JsonValue::Bool(b)
}

#[must_use]
pub fn jsonrpc_response(id: JsonValue, result: JsonValue) -> String {
    json_obj(vec![
        ("jsonrpc", json_str("2.0")),
        ("id", id),
        ("result", result),
    ])
    .to_json_string()
}

#[must_use]
pub fn jsonrpc_error(id: JsonValue, code: i64, message: &str) -> String {
    json_obj(vec![
        ("jsonrpc", json_str("2.0")),
        ("id", id),
        (
            "error",
            json_obj(vec![
                ("code", json_int(code)),
                ("message", json_str(message)),
            ]),
        ),
    ])
    .to_json_string()
}

#[must_use]
pub fn jsonrpc_notification(method: &str, params: JsonValue) -> String {
    json_obj(vec![
        ("jsonrpc", json_str("2.0")),
        ("method", json_str(method)),
        ("params", params),
    ])
    .to_json_string()
}

/// Read one `Content-Length`-framed LSP JSON-RPC payload from `reader`.
/// Returns `Ok(None)` cleanly on EOF before any header line.
pub fn read_lsp_message(reader: &mut dyn BufRead) -> io::Result<Option<String>> {
    let mut content_length: Option<usize> = None;
    let mut saw_header = false;

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            if !saw_header {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF while reading LSP headers",
            ));
        }
        saw_header = true;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let len = val.trim().parse::<usize>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid Content-Length `{}`", val.trim()),
                    )
                })?;
                content_length = Some(len);
            }
        }
    }

    let len = content_length.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
    })?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    String::from_utf8(buf).map(Some).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "LSP message payload is not valid UTF-8",
        )
    })
}

/// Write one `Content-Length`-framed LSP JSON-RPC payload to `writer`.
pub fn write_lsp_message(writer: &mut dyn Write, body: &str) -> io::Result<()> {
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body)?;
    writer.flush()
}

/// Convert a UTF-8 byte offset into LSP 0-based `(line, utf16_character)`.
#[must_use]
pub fn offset_to_lsp_pos(source: &str, byte_offset: u32) -> (u32, u32) {
    let mut target = (byte_offset as usize).min(source.len());
    while target > 0 && !source.is_char_boundary(target) {
        target -= 1;
    }

    let mut line: u32 = 0;
    let mut col: u32 = 0;
    for ch in source[..target].chars() {
        if ch == '\n' {
            line += 1;
            col = 0;
        } else {
            col += ch.len_utf16() as u32;
        }
    }
    (line, col)
}

/// Convert LSP 0-based `(line, utf16_character)` back into a UTF-8 byte offset.
#[must_use]
pub fn lsp_pos_to_offset(source: &str, target_line: u32, target_char: u32) -> usize {
    let mut line: u32 = 0;
    let mut col: u32 = 0;
    for (idx, ch) in source.char_indices() {
        if line == target_line && (col >= target_char || ch == '\n') {
            return idx;
        }
        if ch == '\n' {
            line += 1;
            col = 0;
        } else if line == target_line {
            col += ch.len_utf16() as u32;
        }
    }
    source.len()
}

#[must_use]
pub fn lsp_position(line: u32, character: u32) -> JsonValue {
    json_obj(vec![
        ("line", json_int(i64::from(line))),
        ("character", json_int(i64::from(character))),
    ])
}

#[must_use]
pub fn span_to_lsp_range(source: &str, span: Span) -> JsonValue {
    let (sl, sc) = offset_to_lsp_pos(source, span.start);
    let (el, ec) = offset_to_lsp_pos(source, span.end);
    json_obj(vec![
        ("start", lsp_position(sl, sc)),
        ("end", lsp_position(el, ec)),
    ])
}

#[must_use]
pub fn full_document_range(source: &str) -> JsonValue {
    let (el, ec) = offset_to_lsp_pos(source, source.len() as u32);
    json_obj(vec![
        ("start", lsp_position(0, 0)),
        ("end", lsp_position(el, ec)),
    ])
}

#[must_use]
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    decoded.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded).ok().map(PathBuf::from)
}

#[must_use]
pub fn path_to_uri(path: &Path) -> String {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    format!("file://{}", abs.to_string_lossy())
}
