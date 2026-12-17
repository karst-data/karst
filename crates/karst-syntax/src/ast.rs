//! Surface AST types for Doris 4.x SQL, Iceberg DDL, `MODEL`/`MACRO`/`AUDIT`, and hints.

use crate::span::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    pub value: String,
    pub quoted: bool,
    pub span: Span,
}

impl Ident {
    #[must_use]
    pub fn new(value: impl Into<String>, quoted: bool, span: Span) -> Self {
        Self {
            value: value.into(),
            quoted,
            span,
        }
    }
}

/// 1- to 4-part table identifier (`table`, `db.table`, `catalog.db.table`, `metalake.catalog.db.table`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub parts: Vec<Ident>,
    pub span: Span,
}

impl TableRef {
    #[must_use]
    pub fn display_name(&self) -> String {
        self.parts
            .iter()
            .map(|p| p.value.as_str())
            .collect::<Vec<_>>()
            .join(".")
    }
}

/// Typed Doris `/*+ ... */` optimizer/execution hint.
#[derive(Debug, Clone, PartialEq)]
pub enum Hint {
    SetVar(Vec<(Ident, Expr)>),
    Leading(Vec<Ident>),
    Broadcast,
    Shuffle,
    UseMv(Vec<TableRef>),
    NoUseMv(Vec<TableRef>),
    Raw(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileItem {
    Model(Box<ModelDef>),
    Macro(Box<MacroDef>),
    Audit(Box<AuditDef>),
    Statement(Statement),
    Error(Span),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelDef {
    pub header: ModelHeader,
    pub query: Option<Query>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelHeader {
    pub name: TableRef,
    pub kind: ModelKind,
    pub storage: Option<StorageSpec>,
    pub grain: Vec<Ident>,
    pub audits: Vec<Expr>,
    pub session: Vec<(Ident, Expr)>,
    pub raw_props: Vec<(Ident, Expr)>,
    pub span: Span,
}

impl ModelHeader {
    #[must_use]
    pub fn is_forward_only(&self) -> bool {
        self.raw_props.iter().any(|(k, v)| {
            k.value.eq_ignore_ascii_case("forward_only")
                && match v {
                    Expr::Bool(b) => *b,
                    Expr::Ident(id) => id.value.eq_ignore_ascii_case("true"),
                    Expr::String(s) => s.eq_ignore_ascii_case("true"),
                    _ => false,
                }
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelKind {
    View,
    Full,
    IncrementalByTimeRange {
        time_column: Ident,
        batch_size: Option<String>,
        lookback: Option<u32>,
    },
    IncrementalByUniqueKey {
        unique_key: Vec<Ident>,
    },
    MaterializedView {
        refresh: String,
        partition_by: Vec<Expr>,
    },
    ScdType2 {
        unique_key: Vec<Ident>,
        updated_at: Option<Ident>,
    },
    Seed,
    External,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StorageSpec {
    Doris(DorisStorageSpec),
    Iceberg(IcebergStorageSpec),
    HybridTiered(Box<HybridStorageSpec>),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DorisStorageSpec {
    pub key_model: Option<DorisKeyModel>,
    pub partition_by: Option<String>,
    pub distributed_by: Option<DorisDistribution>,
    pub indexes: Vec<DorisIndex>,
    pub colocate_with: Option<String>,
    pub properties: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DorisKeyType {
    Duplicate,
    Unique,
    Aggregate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DorisKeyModel {
    pub key_type: DorisKeyType,
    pub columns: Vec<Ident>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DorisDistribution {
    Hash {
        columns: Vec<Ident>,
        buckets: DorisBuckets,
    },
    Random {
        buckets: DorisBuckets,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DorisBuckets {
    Count(u32),
    Auto,
    Template(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DorisIndex {
    pub name: Ident,
    pub columns: Vec<Ident>,
    pub using: Option<String>,
    pub properties: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct IcebergStorageSpec {
    pub catalog: Option<Ident>,
    pub partition_by: Vec<Expr>,
    pub sort_order: Vec<OrderByExpr>,
    pub properties: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HybridWriteMode {
    HotFirst,
    ColdFirst,
    DualWrite,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HotTierSpec {
    Managed(DorisStorageSpec),
    External { table: TableRef },
}

#[derive(Debug, Clone, PartialEq)]
pub struct HybridStorageSpec {
    pub watermark_column: Ident,
    pub write_mode: HybridWriteMode,
    pub offload_after: Option<String>,
    pub retain_hot: Option<String>,
    pub hot: HotTierSpec,
    pub cold: IcebergStorageSpec,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MacroDef {
    pub name: Ident,
    pub params: Vec<Ident>,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuditDef {
    pub name: Ident,
    pub args: Vec<Ident>,
    pub query: Query,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Query(Box<Query>),
    CreateTable(Box<CreateTableStmt>),
    CreateView(Box<CreateViewStmt>),
    CreateMaterializedView(Box<CreateMvStmt>),
    RefreshMaterializedView(Box<RefreshMvStmt>),
    Insert(Box<InsertStmt>),
    AlterTableBranch(Box<AlterTableBranchStmt>),
    AdminDdl { sql: String, span: Span },
    Error(Span),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
    pub overwrite: bool,
    pub table: TableRef,
    pub branch: Option<Ident>,
    pub partitions: Vec<Ident>,
    pub label: Option<Ident>,
    pub columns: Vec<Ident>,
    pub source: Query,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateViewStmt {
    pub or_replace: bool,
    pub if_not_exists: bool,
    pub name: TableRef,
    pub columns: Vec<Ident>,
    pub query: Query,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateMvStmt {
    pub if_not_exists: bool,
    pub name: TableRef,
    pub build_mode: Option<String>,
    pub refresh_policy: Option<String>,
    pub refresh_trigger: Option<String>,
    pub partition_by: Option<String>,
    pub storage: Option<DorisStorageSpec>,
    pub query: Query,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshMvStmt {
    pub name: TableRef,
    pub partitions: Vec<Ident>,
    pub policy: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchOp {
    CreateBranch,
    ReplaceBranch,
    DropBranch,
    CreateTag,
    ReplaceTag,
    DropTag,
    FastForward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterTableBranchStmt {
    pub table: TableRef,
    pub op: BranchOp,
    pub if_not_exists: bool,
    pub if_exists: bool,
    pub ref_name: Ident,
    pub target_ref: Option<Ident>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    pub external: bool,
    pub if_not_exists: bool,
    pub name: TableRef,
    pub columns: Vec<ColumnDef>,
    pub storage: Option<StorageSpec>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: Ident,
    pub data_type: String,
    pub agg_type: Option<String>,
    pub nullable: Option<bool>,
    pub default_expr: Option<String>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub with: Vec<Cte>,
    pub body: SetExpr,
    pub order_by: Vec<OrderByExpr>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: Ident,
    pub columns: Vec<Ident>,
    pub query: Query,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetExpr {
    Select(Box<Select>),
    SetOp {
        op: SetOperator,
        all: bool,
        left: Box<SetExpr>,
        right: Box<SetExpr>,
    },
    Values(Vec<Vec<Expr>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOperator {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub hints: Vec<Hint>,
    pub distinct: bool,
    pub projection: Vec<SelectItem>,
    pub from: Vec<TableWithJoins>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub qualify: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    QualifiedWildcard(TableRef),
    Expr { expr: Expr, alias: Option<Ident> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableWithJoins {
    pub relation: TableFactor,
    pub lateral_views: Vec<LateralView>,
    pub joins: Vec<Join>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableFactor {
    Table {
        name: TableRef,
        branch: Option<Ident>,
        time_travel: Option<Box<TimeTravel>>,
        alias: Option<Ident>,
    },
    Derived {
        subquery: Box<Query>,
        alias: Option<Ident>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TimeTravel {
    Version(Expr),
    Timestamp(Expr),
}

#[derive(Debug, Clone, PartialEq)]
pub struct LateralView {
    pub function: Expr,
    pub table_alias: Option<Ident>,
    pub column_aliases: Vec<Ident>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub hints: Vec<Hint>,
    pub kind: JoinKind,
    pub relation: TableFactor,
    pub constraint: Option<JoinConstraint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
    LeftSemi,
    LeftAnti,
    RightSemi,
    RightAnti,
    AsofInner,
    AsofLeft,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JoinConstraint {
    On(Expr),
    Using(Vec<Ident>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderByExpr {
    pub expr: Expr,
    pub asc: Option<bool>,
    pub nulls_first: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOperator {
    Plus,
    Minus,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOperator {
    Plus,
    Minus,
    Multiply,
    Divide,
    IntDivide,
    Modulo,
    Concat,
    Eq,
    NullSafeEq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    And,
    Or,
    Like,
    NotLike,
    Ilike,
    NotIlike,
    Regexp,
    NotRegexp,
    MatchAny,
    MatchAll,
    MatchPhrase,
    MatchPhrasePrefix,
    MatchRegexp,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Ident(Ident),
    CompoundIdent(Vec<Ident>),
    Number(String),
    String(String),
    Bool(bool),
    Null,
    Interval {
        value: Box<Expr>,
        unit: String,
    },
    MacroVar(Ident),
    MacroCall {
        name: Ident,
        args: Vec<Expr>,
    },
    UnaryOp {
        op: UnaryOperator,
        expr: Box<Expr>,
    },
    BinaryOp {
        left: Box<Expr>,
        op: BinaryOperator,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<Query>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        when_then: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        data_type: String,
        try_cast: bool,
    },
    Function {
        name: TableRef,
        distinct: bool,
        args: Vec<Expr>,
        filter: Option<Box<Expr>>,
        over: Option<WindowSpec>,
    },
    Lambda {
        params: Vec<Ident>,
        body: Box<Expr>,
    },
    Subscript {
        expr: Box<Expr>,
        index: Box<Expr>,
    },
    ArrayLit(Vec<Expr>),
    Subquery(Box<Query>),
    Exists {
        subquery: Box<Query>,
        negated: bool,
    },
    Extract {
        field: String,
        expr: Box<Expr>,
    },
    Rollup(Vec<Expr>),
    Cube(Vec<Expr>),
    GroupingSets(Vec<Vec<Expr>>),
    Error(Span),
}
