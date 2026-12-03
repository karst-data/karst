//! Pure-Rust Doris 4.x + Iceberg + `@macro` SQL frontend (`karst-syntax`).

pub mod ast;
pub mod diagnostic;
pub mod format;
pub mod lexer;
pub mod parser;
pub mod span;
pub mod token;

pub use ast::FileItem;
pub use diagnostic::{Diagnostic, Severity};
pub use format::{format_file, normalize_file};
pub use parser::{parse_file, parse_query, ParseResult};
pub use span::Span;

/// Substitute `${VAR}` template placeholders in `source` using `vars`.
///
/// Matches `${KEY}` where `KEY` is `[A-Za-z_][A-Za-z0-9_]*`. Keys present in `vars`
/// are replaced with their values; unknown placeholders are left unchanged.
#[must_use]
pub fn interpolate_template_vars(
    source: &str,
    vars: &std::collections::BTreeMap<String, String>,
) -> String {
    if vars.is_empty() {
        return source.to_string();
    }
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            if let Some(first) = bytes.get(i + 2).copied() {
                if first.is_ascii_alphabetic() || first == b'_' {
                    let mut j = i + 3;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'}') {
                        let key = &source[i + 2..j];
                        if let Some(val) = vars.get(key) {
                            out.push_str(val);
                            i = j + 1;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = source[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Parse and canonically format a SQL/model file while preserving trivia and hints.
#[must_use]
pub fn format_sql(source: &str) -> ParseResult<String> {
    let parsed = parse_file(source);
    let formatted = format_file(&parsed.value, &parsed.trivia);
    ParseResult {
        value: formatted,
        diagnostics: parsed.diagnostics,
        trivia: parsed.trivia,
    }
}

/// Parse and emit deterministic normalized SQL (stripped of comments/whitespace noise) for hashing.
#[must_use]
pub fn normalize_sql(source: &str) -> ParseResult<String> {
    let parsed = parse_file(source);
    let normalized = normalize_file(&parsed.value);
    ParseResult {
        value: normalized,
        diagnostics: parsed.diagnostics,
        trivia: parsed.trivia,
    }
}
