//! Non-fatal compiler diagnostics with human-readable rendering.

use std::fmt::Write;

use crate::span::{SourceFile, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub span: Span,
    pub message: String,
    pub help: Option<String>,
}

impl Diagnostic {
    #[must_use]
    pub fn error(span: Span, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Error,
            span,
            message: message.into(),
            help: None,
        }
    }

    #[must_use]
    pub fn warning(span: Span, message: impl Into<String>) -> Self {
        Self {
            severity: Severity::Warning,
            span,
            message: message.into(),
            help: None,
        }
    }

    #[must_use]
    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Render a compiler-style diagnostic snippet pointing at `self.span`.
    #[must_use]
    pub fn render(&self, filename: &str, source: &str) -> String {
        let sf = SourceFile::new(source);
        let start_lc = sf.line_col(self.span.start);
        let end_lc = sf.line_col(self.span.end.max(self.span.start));
        let line_str = sf.line_text(start_lc.line);
        let label = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let line_num = start_lc.line.to_string();
        let gutter_pad = " ".repeat(line_num.len());

        let caret_len = if start_lc.line == end_lc.line && end_lc.col > start_lc.col {
            end_lc.col - start_lc.col
        } else {
            1
        };
        let caret_pad = " ".repeat(start_lc.col.saturating_sub(1));
        let carets = "^".repeat(caret_len.max(1));

        let mut out = String::new();
        let _ = writeln!(out, "{label}: {}", self.message);
        let _ = writeln!(
            out,
            "{gutter_pad} --> {filename}:{}:{}",
            start_lc.line, start_lc.col
        );
        let _ = writeln!(out, "{gutter_pad} |");
        let _ = writeln!(out, "{line_num} | {line_str}");
        let _ = write!(out, "{gutter_pad} | {caret_pad}{carets}");
        if let Some(help) = &self.help {
            let _ = write!(out, "\n{gutter_pad} = help: {help}");
        }
        out
    }
}
