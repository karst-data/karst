//! Byte spans and source line/column mapping for diagnostics.

/// Half-open UTF-8 byte offset span `[start, end)` in a source string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    #[must_use]
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    #[must_use]
    pub const fn merge(self, other: Self) -> Self {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Self { start, end }
    }

    #[must_use]
    pub const fn len(self) -> u32 {
        self.end.saturating_sub(self.start)
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

/// 1-based line and column coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
}

/// Indexed view of a source string for fast offset-to-line/col lookup.
pub struct SourceFile<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> SourceFile<'a> {
    #[must_use]
    pub fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            source,
            line_starts,
        }
    }

    #[must_use]
    pub fn line_col(&self, byte_offset: u32) -> LineCol {
        let offset = (byte_offset as usize).min(self.source.len());
        let line_idx = match self.line_starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let col = self.source[line_start..offset].chars().count() + 1;
        LineCol {
            line: line_idx + 1,
            col,
        }
    }

    #[must_use]
    pub fn line_text(&self, line_1_based: usize) -> &'a str {
        if line_1_based == 0 || line_1_based > self.line_starts.len() {
            return "";
        }
        let start = self.line_starts[line_1_based - 1];
        let end = if line_1_based < self.line_starts.len() {
            self.line_starts[line_1_based]
        } else {
            self.source.len()
        };
        self.source[start..end].trim_end_matches(['\r', '\n'])
    }
}
