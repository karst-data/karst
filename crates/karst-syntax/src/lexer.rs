//! Doris 4.x + Iceberg + `@macro` lexer preserving trivia and `/*+ ... */` hints.

use crate::diagnostic::Diagnostic;
use crate::span::Span;
use crate::token::{Keyword, Token, TokenKind, Trivia, TriviaKind, TriviaStore};

#[derive(Debug, Clone)]
pub struct LexOutput {
    pub tokens: Vec<Token>,
    pub trivia: TriviaStore,
    pub diagnostics: Vec<Diagnostic>,
}

#[must_use]
pub fn tokenize(source: &str) -> LexOutput {
    let mut lexer = Lexer::new(source);
    lexer.run();
    LexOutput {
        tokens: lexer.tokens,
        trivia: lexer.trivia,
        diagnostics: lexer.diagnostics,
    }
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    tokens: Vec<Token>,
    trivia: TriviaStore,
    pending_trivia: Vec<Trivia>,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            tokens: Vec::new(),
            trivia: TriviaStore::default(),
            pending_trivia: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn run(&mut self) {
        while let Some(b) = self.peek_byte() {
            if b.is_ascii_whitespace() {
                self.pos += 1;
                continue;
            }

            // Line comments: `-- ...` or `# ...` (MySQL/Doris style)
            if (b == b'-' && self.peek_byte_at(1) == Some(b'-')) || b == b'#' {
                let start = self.pos;
                while let Some(c) = self.peek_byte() {
                    if c == b'\n' {
                        break;
                    }
                    self.pos += 1;
                }
                self.pending_trivia.push(Trivia {
                    kind: TriviaKind::LineComment,
                    text: self.src[start..self.pos].to_string(),
                    span: Span::new(start as u32, self.pos as u32),
                });
                continue;
            }

            // Block comments `/* ... */` vs optimizer hints `/*+ ... */`
            if b == b'/' && self.peek_byte_at(1) == Some(b'*') {
                let start = self.pos;
                let is_hint = self.peek_byte_at(2) == Some(b'+');
                self.pos += 2;
                let mut closed = false;
                while self.pos < self.bytes.len() {
                    if self.bytes[self.pos] == b'*' && self.peek_byte_at(1) == Some(b'/') {
                        self.pos += 2;
                        closed = true;
                        break;
                    }
                    self.pos += 1;
                }
                let span = Span::new(start as u32, self.pos as u32);
                if !closed {
                    self.diagnostics.push(Diagnostic::error(
                        span,
                        if is_hint {
                            "unterminated optimizer hint `/*+ ... */`"
                        } else {
                            "unterminated block comment `/* ... */`"
                        },
                    ));
                }
                if is_hint {
                    let body_start = start + 3;
                    let body_end = if closed { self.pos - 2 } else { self.pos };
                    let body = self.src[body_start..body_end].trim().to_string();
                    self.push_token(TokenKind::Hint(body), span);
                } else {
                    self.pending_trivia.push(Trivia {
                        kind: TriviaKind::BlockComment,
                        text: self.src[start..self.pos].to_string(),
                        span,
                    });
                }
                continue;
            }

            // Macro identifier `@name` or MySQL/Doris host separator `@` (`'user'@'%'`)
            if b == b'@' {
                let start = self.pos;
                self.pos += 1;
                if let Some(next) = self.peek_byte() {
                    if is_ident_start(next) {
                        while let Some(c) = self.peek_byte() {
                            if is_ident_continue(c) {
                                self.pos += 1;
                            } else {
                                break;
                            }
                        }
                        let name = self.src[start + 1..self.pos].to_string();
                        self.push_token(
                            TokenKind::MacroIdent(name),
                            Span::new(start as u32, self.pos as u32),
                        );
                        continue;
                    }
                }
                self.push_token(TokenKind::At, Span::new(start as u32, self.pos as u32));
                continue;
            }

            // Quoted identifiers: `` `...` `` or `"..."`
            if b == b'`' || b == b'"' {
                self.lex_quoted_ident(b);
                continue;
            }

            // Single-quoted string literal
            if b == b'\'' {
                self.lex_string();
                continue;
            }

            // Numeric literal
            if b.is_ascii_digit() {
                self.lex_number();
                continue;
            }

            // Unquoted identifier / keyword (or embedded `${VAR}` template segment)
            if is_ident_start(b) {
                let start = self.pos;
                self.pos += 1;
                loop {
                    if self.try_consume_template_var() {
                        continue;
                    }
                    if let Some(c) = self.peek_byte() {
                        if is_ident_continue(c) {
                            self.pos += 1;
                            continue;
                        }
                    }
                    break;
                }
                let word = &self.src[start..self.pos];
                let kind = Keyword::from_ident(word)
                    .map(TokenKind::Keyword)
                    .unwrap_or_else(|| TokenKind::Ident(word.to_string()));
                self.push_token(kind, Span::new(start as u32, self.pos as u32));
                continue;
            }

            // Standalone `${VAR}` template placeholder (or prefix like `${PREFIX}_tbl`)
            if b == b'$' {
                let start = self.pos;
                if self.try_consume_template_var() {
                    loop {
                        if self.try_consume_template_var() {
                            continue;
                        }
                        if let Some(c) = self.peek_byte() {
                            if is_ident_continue(c) {
                                self.pos += 1;
                                continue;
                            }
                        }
                        break;
                    }
                    let word = &self.src[start..self.pos];
                    self.push_token(
                        TokenKind::Ident(word.to_string()),
                        Span::new(start as u32, self.pos as u32),
                    );
                    continue;
                }
            }

            // Multi-char and single-char operators/punctuation
            self.lex_punct();
        }

        let eof_pos = self.src.len() as u32;
        self.push_token(TokenKind::Eof, Span::new(eof_pos, eof_pos));
    }

    fn lex_quoted_ident(&mut self, quote: u8) {
        let start = self.pos;
        self.pos += 1;
        let mut out = String::new();
        let mut closed = false;
        while let Some(ch) = self.peek_char() {
            if quote == b'"' && ch == '\\' {
                self.pos += 1;
                if let Some(esc) = self.peek_char() {
                    self.pos += esc.len_utf8();
                    match esc {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                    continue;
                }
                break;
            }
            if ch == quote as char {
                self.pos += 1;
                if self.peek_byte() == Some(quote) {
                    self.pos += 1;
                    out.push(quote as char);
                    continue;
                }
                closed = true;
                break;
            }
            self.pos += ch.len_utf8();
            out.push(ch);
        }
        let span = Span::new(start as u32, self.pos as u32);
        if !closed {
            self.diagnostics.push(Diagnostic::error(
                span,
                format!("unterminated quoted identifier `{}`", quote as char),
            ));
        }
        self.push_token(
            TokenKind::QuotedIdent {
                value: out,
                quote: quote as char,
            },
            span,
        );
    }

    fn lex_string(&mut self) {
        let start = self.pos;
        self.pos += 1;
        let mut out = String::new();
        let mut closed = false;
        while let Some(ch) = self.peek_char() {
            if ch == '\\' {
                self.pos += 1;
                if let Some(esc) = self.peek_char() {
                    self.pos += esc.len_utf8();
                    match esc {
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '\\' => out.push('\\'),
                        '\'' => out.push('\''),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                    continue;
                }
                break;
            }
            if ch == '\'' {
                self.pos += 1;
                if self.peek_byte() == Some(b'\'') {
                    self.pos += 1;
                    out.push('\'');
                    continue;
                }
                closed = true;
                break;
            }
            self.pos += ch.len_utf8();
            out.push(ch);
        }
        let span = Span::new(start as u32, self.pos as u32);
        if !closed {
            self.diagnostics
                .push(Diagnostic::error(span, "unterminated string literal"));
        }
        self.push_token(TokenKind::StringLit(out), span);
    }

    fn lex_number(&mut self) {
        let start = self.pos;
        while let Some(c) = self.peek_byte() {
            if c.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.peek_byte() == Some(b'.')
            && self.peek_byte_at(1).is_some_and(|c| c.is_ascii_digit())
        {
            self.pos += 1;
            while let Some(c) = self.peek_byte() {
                if c.is_ascii_digit() {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }
        if matches!(self.peek_byte(), Some(b'e' | b'E')) {
            let save = self.pos;
            self.pos += 1;
            if matches!(self.peek_byte(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.peek_byte().is_some_and(|c| c.is_ascii_digit()) {
                while let Some(c) = self.peek_byte() {
                    if c.is_ascii_digit() {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            } else {
                self.pos = save;
            }
        }
        self.push_token(
            TokenKind::Number(self.src[start..self.pos].to_string()),
            Span::new(start as u32, self.pos as u32),
        );
    }

    fn lex_punct(&mut self) {
        let start = self.pos;
        let b = self.bytes[self.pos];
        let next = self.peek_byte_at(1);
        let next2 = self.peek_byte_at(2);

        let (kind, len) = match (b, next, next2) {
            (b'<', Some(b'='), Some(b'>')) => (TokenKind::NullSafeEq, 3),
            (b'<', Some(b'='), _) => (TokenKind::Lte, 2),
            (b'<', Some(b'>'), _) => (TokenKind::Neq, 2),
            (b'!', Some(b'='), _) => (TokenKind::Neq, 2),
            (b'>', Some(b'='), _) => (TokenKind::Gte, 2),
            (b'-', Some(b'>'), _) => (TokenKind::Arrow, 2),
            (b':', Some(b':'), _) => (TokenKind::DoubleColon, 2),
            (b'|', Some(b'|'), _) => (TokenKind::Concat, 2),
            (b'&', Some(b'&'), _) => (TokenKind::AndAnd, 2),
            (b'(', _, _) => (TokenKind::LParen, 1),
            (b')', _, _) => (TokenKind::RParen, 1),
            (b'[', _, _) => (TokenKind::LBracket, 1),
            (b']', _, _) => (TokenKind::RBracket, 1),
            (b'{', _, _) => (TokenKind::LBrace, 1),
            (b'}', _, _) => (TokenKind::RBrace, 1),
            (b',', _, _) => (TokenKind::Comma, 1),
            (b'.', _, _) => (TokenKind::Dot, 1),
            (b';', _, _) => (TokenKind::Semicolon, 1),
            (b':', _, _) => (TokenKind::Colon, 1),
            (b'+', _, _) => (TokenKind::Plus, 1),
            (b'-', _, _) => (TokenKind::Minus, 1),
            (b'*', _, _) => (TokenKind::Star, 1),
            (b'/', _, _) => (TokenKind::Slash, 1),
            (b'%', _, _) => (TokenKind::Percent, 1),
            (b'=', _, _) => (TokenKind::Eq, 1),
            (b'<', _, _) => (TokenKind::Lt, 1),
            (b'>', _, _) => (TokenKind::Gt, 1),
            _ => {
                let ch = self.peek_char().unwrap_or('?');
                self.pos += ch.len_utf8();
                let span = Span::new(start as u32, self.pos as u32);
                self.diagnostics.push(Diagnostic::error(
                    span,
                    format!("unexpected character `{ch}`"),
                ));
                return;
            }
        };

        self.pos += len;
        self.push_token(kind, Span::new(start as u32, self.pos as u32));
    }

    fn push_token(&mut self, kind: TokenKind, span: Span) {
        let idx = self.tokens.len();
        for item in self.pending_trivia.drain(..) {
            self.trivia.push(idx, item);
        }
        self.tokens.push(Token { kind, span });
    }

    fn try_consume_template_var(&mut self) -> bool {
        if self.peek_byte() != Some(b'$') || self.peek_byte_at(1) != Some(b'{') {
            return false;
        }
        let Some(first) = self.peek_byte_at(2) else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return false;
        }
        let mut offset = 3;
        while let Some(c) = self.peek_byte_at(offset) {
            if c == b'}' {
                self.pos += offset + 1;
                return true;
            }
            if c.is_ascii_alphanumeric() || c == b'_' {
                offset += 1;
            } else {
                return false;
            }
        }
        false
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_byte_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn peek_char(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }
}

const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

const fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}
