//! Token kinds, SQL/Doris/Iceberg keywords, and trivia side-table.

use std::collections::BTreeMap;

use crate::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriviaKind {
    LineComment,
    BlockComment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trivia {
    pub kind: TriviaKind,
    pub text: String,
    pub span: Span,
}

/// Comment trivia anchored by the index of the token immediately following it
/// (or `tokens.len() - 1` for trailing comments before `Eof`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriviaStore {
    by_token: BTreeMap<usize, Vec<Trivia>>,
}

impl TriviaStore {
    pub fn push(&mut self, token_index: usize, trivia: Trivia) {
        self.by_token.entry(token_index).or_default().push(trivia);
    }

    #[must_use]
    pub fn leading(&self, token_index: usize) -> &[Trivia] {
        self.by_token
            .get(&token_index)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_token.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, &[Trivia])> {
        self.by_token
            .iter()
            .map(|(&idx, list)| (idx, list.as_slice()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Keyword(Keyword),
    Ident(String),
    QuotedIdent { value: String, quote: char },
    MacroIdent(String),
    At,
    Hint(String),
    Number(String),
    StringLit(String),
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Dot,
    Semicolon,
    Colon,
    DoubleColon,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Eq,
    NullSafeEq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Arrow,
    Concat,
    AndAnd,
    Eof,
}

impl TokenKind {
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Keyword(k) => k.as_str().to_string(),
            Self::Ident(s) => format!("identifier `{s}`"),
            Self::QuotedIdent { value, quote } => {
                format!("quoted identifier {quote}{value}{quote}")
            }
            Self::MacroIdent(s) => format!("macro `@{s}`"),
            Self::At => "`@`".to_string(),
            Self::Hint(_) => "optimizer hint `/*+ ... */`".to_string(),
            Self::Number(n) => format!("number `{n}`"),
            Self::StringLit(_) => "string literal".to_string(),
            Self::LParen => "`(`".to_string(),
            Self::RParen => "`)`".to_string(),
            Self::LBracket => "`[`".to_string(),
            Self::RBracket => "`]`".to_string(),
            Self::LBrace => "`{`".to_string(),
            Self::RBrace => "`}`".to_string(),
            Self::Comma => "`,`".to_string(),
            Self::Dot => "`.`".to_string(),
            Self::Semicolon => "`;`".to_string(),
            Self::Colon => "`:`".to_string(),
            Self::DoubleColon => "`::`".to_string(),
            Self::Plus => "`+`".to_string(),
            Self::Minus => "`-`".to_string(),
            Self::Star => "`*`".to_string(),
            Self::Slash => "`/`".to_string(),
            Self::Percent => "`%`".to_string(),
            Self::Eq => "`=`".to_string(),
            Self::NullSafeEq => "`<=>`".to_string(),
            Self::Neq => "`!=`".to_string(),
            Self::Lt => "`<`".to_string(),
            Self::Lte => "`<=`".to_string(),
            Self::Gt => "`>`".to_string(),
            Self::Gte => "`>=`".to_string(),
            Self::Arrow => "`->`".to_string(),
            Self::Concat => "`||`".to_string(),
            Self::AndAnd => "`&&`".to_string(),
            Self::Eof => "end of file".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Keyword {
    Model,
    Macro,
    Audit,
    Select,
    From,
    Where,
    With,
    Recursive,
    As,
    Distinct,
    All,
    Join,
    Inner,
    Left,
    Right,
    Full,
    Cross,
    Semi,
    Anti,
    Outer,
    Asof,
    On,
    Using,
    Lateral,
    View,
    Group,
    By,
    Having,
    Qualify,
    Order,
    Asc,
    Desc,
    Nulls,
    First,
    Last,
    Limit,
    Offset,
    Union,
    Intersect,
    Except,
    Values,
    And,
    Or,
    Not,
    Is,
    Null,
    True,
    False,
    In,
    Between,
    Like,
    Ilike,
    Regexp,
    Rlike,
    Div,
    MatchAny,
    MatchAll,
    MatchPhrase,
    MatchPhrasePrefix,
    MatchRegexp,
    Case,
    When,
    Then,
    Else,
    End,
    Cast,
    TryCast,
    Over,
    Partition,
    Rows,
    Range,
    List,
    Unbounded,
    Preceding,
    Following,
    Current,
    Row,
    For,
    Version,
    Time,
    Of,
    Create,
    External,
    Table,
    If,
    Exists,
    Duplicate,
    Unique,
    Aggregate,
    Key,
    Distributed,
    Hash,
    Random,
    Buckets,
    Auto,
    Index,
    Inverted,
    Bloom,
    Properties,
    Interval,
    Day,
    Days,
    Hour,
    Hours,
    Minute,
    Minutes,
    Second,
    Seconds,
    Month,
    Months,
    Year,
    Years,
    Replace,
    Temporary,
    Insert,
    Into,
    Overwrite,
    Label,
    Build,
    Immediate,
    Deferred,
    Refresh,
    Manual,
    Complete,
    Materialized,
    Grouping,
    Sets,
    Rollup,
    Cube,
    Extract,
    Branch,
    Tag,
    Alter,
    Drop,
    Default,
    UseMv,
    NoUseMv,
    Partitions,
}

impl Keyword {
    #[must_use]
    pub fn from_ident(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "MODEL" => Some(Self::Model),
            "MACRO" => Some(Self::Macro),
            "AUDIT" => Some(Self::Audit),
            "SELECT" => Some(Self::Select),
            "FROM" => Some(Self::From),
            "WHERE" => Some(Self::Where),
            "WITH" => Some(Self::With),
            "RECURSIVE" => Some(Self::Recursive),
            "AS" => Some(Self::As),
            "DISTINCT" => Some(Self::Distinct),
            "ALL" => Some(Self::All),
            "JOIN" => Some(Self::Join),
            "INNER" => Some(Self::Inner),
            "LEFT" => Some(Self::Left),
            "RIGHT" => Some(Self::Right),
            "FULL" => Some(Self::Full),
            "CROSS" => Some(Self::Cross),
            "SEMI" => Some(Self::Semi),
            "ANTI" => Some(Self::Anti),
            "OUTER" => Some(Self::Outer),
            "ASOF" => Some(Self::Asof),
            "ON" => Some(Self::On),
            "USING" => Some(Self::Using),
            "LATERAL" => Some(Self::Lateral),
            "VIEW" => Some(Self::View),
            "GROUP" => Some(Self::Group),
            "BY" => Some(Self::By),
            "HAVING" => Some(Self::Having),
            "QUALIFY" => Some(Self::Qualify),
            "ORDER" => Some(Self::Order),
            "ASC" => Some(Self::Asc),
            "DESC" => Some(Self::Desc),
            "NULLS" => Some(Self::Nulls),
            "FIRST" => Some(Self::First),
            "LAST" => Some(Self::Last),
            "LIMIT" => Some(Self::Limit),
            "OFFSET" => Some(Self::Offset),
            "UNION" => Some(Self::Union),
            "INTERSECT" => Some(Self::Intersect),
            "EXCEPT" => Some(Self::Except),
            "VALUES" => Some(Self::Values),
            "AND" => Some(Self::And),
            "OR" => Some(Self::Or),
            "NOT" => Some(Self::Not),
            "IS" => Some(Self::Is),
            "NULL" => Some(Self::Null),
            "TRUE" => Some(Self::True),
            "FALSE" => Some(Self::False),
            "IN" => Some(Self::In),
            "BETWEEN" => Some(Self::Between),
            "LIKE" => Some(Self::Like),
            "ILIKE" => Some(Self::Ilike),
            "REGEXP" => Some(Self::Regexp),
            "RLIKE" => Some(Self::Rlike),
            "DIV" => Some(Self::Div),
            "MATCH_ANY" => Some(Self::MatchAny),
            "MATCH_ALL" => Some(Self::MatchAll),
            "MATCH_PHRASE" => Some(Self::MatchPhrase),
            "MATCH_PHRASE_PREFIX" => Some(Self::MatchPhrasePrefix),
            "MATCH_REGEXP" => Some(Self::MatchRegexp),
            "CASE" => Some(Self::Case),
            "WHEN" => Some(Self::When),
            "THEN" => Some(Self::Then),
            "ELSE" => Some(Self::Else),
            "END" => Some(Self::End),
            "CAST" => Some(Self::Cast),
            "TRY_CAST" => Some(Self::TryCast),
            "OVER" => Some(Self::Over),
            "PARTITION" => Some(Self::Partition),
            "ROWS" => Some(Self::Rows),
            "RANGE" => Some(Self::Range),
            "LIST" => Some(Self::List),
            "UNBOUNDED" => Some(Self::Unbounded),
            "PRECEDING" => Some(Self::Preceding),
            "FOLLOWING" => Some(Self::Following),
            "CURRENT" => Some(Self::Current),
            "ROW" => Some(Self::Row),
            "FOR" => Some(Self::For),
            "VERSION" => Some(Self::Version),
            "TIME" => Some(Self::Time),
            "OF" => Some(Self::Of),
            "CREATE" => Some(Self::Create),
            "EXTERNAL" => Some(Self::External),
            "TABLE" => Some(Self::Table),
            "IF" => Some(Self::If),
            "EXISTS" => Some(Self::Exists),
            "DUPLICATE" => Some(Self::Duplicate),
            "UNIQUE" => Some(Self::Unique),
            "AGGREGATE" => Some(Self::Aggregate),
            "KEY" => Some(Self::Key),
            "DISTRIBUTED" => Some(Self::Distributed),
            "HASH" => Some(Self::Hash),
            "RANDOM" => Some(Self::Random),
            "BUCKETS" => Some(Self::Buckets),
            "AUTO" => Some(Self::Auto),
            "INDEX" => Some(Self::Index),
            "INVERTED" => Some(Self::Inverted),
            "BLOOM" => Some(Self::Bloom),
            "PROPERTIES" => Some(Self::Properties),
            "INTERVAL" => Some(Self::Interval),
            "DAY" => Some(Self::Day),
            "DAYS" => Some(Self::Days),
            "HOUR" => Some(Self::Hour),
            "HOURS" => Some(Self::Hours),
            "MINUTE" => Some(Self::Minute),
            "MINUTES" => Some(Self::Minutes),
            "SECOND" => Some(Self::Second),
            "SECONDS" => Some(Self::Seconds),
            "MONTH" => Some(Self::Month),
            "MONTHS" => Some(Self::Months),
            "YEAR" => Some(Self::Year),
            "YEARS" => Some(Self::Years),
            "REPLACE" => Some(Self::Replace),
            "TEMPORARY" => Some(Self::Temporary),
            "INSERT" => Some(Self::Insert),
            "INTO" => Some(Self::Into),
            "OVERWRITE" => Some(Self::Overwrite),
            "LABEL" => Some(Self::Label),
            "BUILD" => Some(Self::Build),
            "IMMEDIATE" => Some(Self::Immediate),
            "DEFERRED" => Some(Self::Deferred),
            "REFRESH" => Some(Self::Refresh),
            "MANUAL" => Some(Self::Manual),
            "COMPLETE" => Some(Self::Complete),
            "MATERIALIZED" => Some(Self::Materialized),
            "GROUPING" => Some(Self::Grouping),
            "SETS" => Some(Self::Sets),
            "ROLLUP" => Some(Self::Rollup),
            "CUBE" => Some(Self::Cube),
            "EXTRACT" => Some(Self::Extract),
            "BRANCH" => Some(Self::Branch),
            "TAG" => Some(Self::Tag),
            "ALTER" => Some(Self::Alter),
            "DROP" => Some(Self::Drop),
            "DEFAULT" => Some(Self::Default),
            "USE_MV" => Some(Self::UseMv),
            "NO_USE_MV" => Some(Self::NoUseMv),
            "PARTITIONS" => Some(Self::Partitions),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Model => "MODEL",
            Self::Macro => "MACRO",
            Self::Audit => "AUDIT",
            Self::Select => "SELECT",
            Self::From => "FROM",
            Self::Where => "WHERE",
            Self::With => "WITH",
            Self::Recursive => "RECURSIVE",
            Self::As => "AS",
            Self::Distinct => "DISTINCT",
            Self::All => "ALL",
            Self::Join => "JOIN",
            Self::Inner => "INNER",
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
            Self::Full => "FULL",
            Self::Cross => "CROSS",
            Self::Semi => "SEMI",
            Self::Anti => "ANTI",
            Self::Outer => "OUTER",
            Self::Asof => "ASOF",
            Self::On => "ON",
            Self::Using => "USING",
            Self::Lateral => "LATERAL",
            Self::View => "VIEW",
            Self::Group => "GROUP",
            Self::By => "BY",
            Self::Having => "HAVING",
            Self::Qualify => "QUALIFY",
            Self::Order => "ORDER",
            Self::Asc => "ASC",
            Self::Desc => "DESC",
            Self::Nulls => "NULLS",
            Self::First => "FIRST",
            Self::Last => "LAST",
            Self::Limit => "LIMIT",
            Self::Offset => "OFFSET",
            Self::Union => "UNION",
            Self::Intersect => "INTERSECT",
            Self::Except => "EXCEPT",
            Self::Values => "VALUES",
            Self::And => "AND",
            Self::Or => "OR",
            Self::Not => "NOT",
            Self::Is => "IS",
            Self::Null => "NULL",
            Self::True => "TRUE",
            Self::False => "FALSE",
            Self::In => "IN",
            Self::Between => "BETWEEN",
            Self::Like => "LIKE",
            Self::Ilike => "ILIKE",
            Self::Regexp => "REGEXP",
            Self::Rlike => "RLIKE",
            Self::Div => "DIV",
            Self::MatchAny => "MATCH_ANY",
            Self::MatchAll => "MATCH_ALL",
            Self::MatchPhrase => "MATCH_PHRASE",
            Self::MatchPhrasePrefix => "MATCH_PHRASE_PREFIX",
            Self::MatchRegexp => "MATCH_REGEXP",
            Self::Case => "CASE",
            Self::When => "WHEN",
            Self::Then => "THEN",
            Self::Else => "ELSE",
            Self::End => "END",
            Self::Cast => "CAST",
            Self::TryCast => "TRY_CAST",
            Self::Over => "OVER",
            Self::Partition => "PARTITION",
            Self::Rows => "ROWS",
            Self::Range => "RANGE",
            Self::List => "LIST",
            Self::Unbounded => "UNBOUNDED",
            Self::Preceding => "PRECEDING",
            Self::Following => "FOLLOWING",
            Self::Current => "CURRENT",
            Self::Row => "ROW",
            Self::For => "FOR",
            Self::Version => "VERSION",
            Self::Time => "TIME",
            Self::Of => "OF",
            Self::Create => "CREATE",
            Self::External => "EXTERNAL",
            Self::Table => "TABLE",
            Self::If => "IF",
            Self::Exists => "EXISTS",
            Self::Duplicate => "DUPLICATE",
            Self::Unique => "UNIQUE",
            Self::Aggregate => "AGGREGATE",
            Self::Key => "KEY",
            Self::Distributed => "DISTRIBUTED",
            Self::Hash => "HASH",
            Self::Random => "RANDOM",
            Self::Buckets => "BUCKETS",
            Self::Auto => "AUTO",
            Self::Index => "INDEX",
            Self::Inverted => "INVERTED",
            Self::Bloom => "BLOOM",
            Self::Properties => "PROPERTIES",
            Self::Interval => "INTERVAL",
            Self::Day => "DAY",
            Self::Days => "DAYS",
            Self::Hour => "HOUR",
            Self::Hours => "HOURS",
            Self::Minute => "MINUTE",
            Self::Minutes => "MINUTES",
            Self::Second => "SECOND",
            Self::Seconds => "SECONDS",
            Self::Month => "MONTH",
            Self::Months => "MONTHS",
            Self::Year => "YEAR",
            Self::Years => "YEARS",
            Self::Replace => "REPLACE",
            Self::Temporary => "TEMPORARY",
            Self::Insert => "INSERT",
            Self::Into => "INTO",
            Self::Overwrite => "OVERWRITE",
            Self::Label => "LABEL",
            Self::Build => "BUILD",
            Self::Immediate => "IMMEDIATE",
            Self::Deferred => "DEFERRED",
            Self::Refresh => "REFRESH",
            Self::Manual => "MANUAL",
            Self::Complete => "COMPLETE",
            Self::Materialized => "MATERIALIZED",
            Self::Grouping => "GROUPING",
            Self::Sets => "SETS",
            Self::Rollup => "ROLLUP",
            Self::Cube => "CUBE",
            Self::Extract => "EXTRACT",
            Self::Branch => "BRANCH",
            Self::Tag => "TAG",
            Self::Alter => "ALTER",
            Self::Drop => "DROP",
            Self::Default => "DEFAULT",
            Self::UseMv => "USE_MV",
            Self::NoUseMv => "NO_USE_MV",
            Self::Partitions => "PARTITIONS",
        }
    }

    #[must_use]
    pub const fn is_time_unit(self) -> bool {
        matches!(
            self,
            Self::Day
                | Self::Days
                | Self::Hour
                | Self::Hours
                | Self::Minute
                | Self::Minutes
                | Self::Second
                | Self::Seconds
                | Self::Month
                | Self::Months
                | Self::Year
                | Self::Years
        )
    }

    /// Keywords that are commonly used unquoted as column/property/attribute names.
    #[must_use]
    pub const fn is_non_reserved_ident(self) -> bool {
        matches!(
            self,
            Self::Model
                | Self::Macro
                | Self::Audit
                | Self::Key
                | Self::View
                | Self::First
                | Self::Last
                | Self::Auto
                | Self::Hash
                | Self::Random
                | Self::Buckets
                | Self::Index
                | Self::Inverted
                | Self::Bloom
                | Self::Properties
                | Self::Range
                | Self::List
                | Self::Rows
                | Self::Partition
                | Self::Version
                | Self::Time
                | Self::Current
                | Self::Row
                | Self::Replace
                | Self::Temporary
                | Self::External
                | Self::Duplicate
                | Self::Unique
                | Self::Aggregate
                | Self::Day
                | Self::Days
                | Self::Hour
                | Self::Hours
                | Self::Minute
                | Self::Minutes
                | Self::Second
                | Self::Seconds
                | Self::Month
                | Self::Months
                | Self::Year
                | Self::Years
                | Self::Of
                | Self::Offset
                | Self::Label
                | Self::Build
                | Self::Immediate
                | Self::Deferred
                | Self::Refresh
                | Self::Manual
                | Self::Complete
                | Self::Materialized
                | Self::Grouping
                | Self::Sets
                | Self::Rollup
                | Self::Cube
                | Self::Extract
                | Self::Branch
                | Self::Tag
                | Self::Partitions
                | Self::Default
                | Self::Asof
        )
    }
}
