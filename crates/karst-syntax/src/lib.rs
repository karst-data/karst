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
