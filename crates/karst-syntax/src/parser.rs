//! Recursive-descent + Pratt parser for Doris 4.x SQL, Iceberg DDL, and `karst` directives.

use crate::ast::{
    AlterTableBranchStmt, AuditDef, BinaryOperator, BranchOp, ColumnDef, CreateMvStmt,
    CreateTableStmt, CreateViewStmt, Cte, DorisBuckets, DorisDistribution, DorisIndex,
    DorisKeyModel, DorisKeyType, DorisStorageSpec, Expr, FileItem, Hint, HotTierSpec,
    HybridStorageSpec, HybridWriteMode, IcebergStorageSpec, Ident, InsertStmt, Join,
    JoinConstraint, JoinKind, LateralView, MacroDef, ModelDef, ModelHeader, ModelKind, OrderByExpr,
    Query, RefreshMvStmt, Select, SelectItem, SetExpr, SetOperator, Statement, StorageSpec,
    TableFactor, TableRef, TableWithJoins, TimeTravel, UnaryOperator, WindowSpec,
};
use crate::diagnostic::Diagnostic;
use crate::lexer::tokenize;
use crate::span::Span;
use crate::token::{Keyword, Token, TokenKind, TriviaStore};

#[derive(Debug, Clone)]
pub struct ParseResult<T> {
    pub value: T,
    pub diagnostics: Vec<Diagnostic>,
    pub trivia: TriviaStore,
}

#[must_use]
pub fn parse_file(source: &str) -> ParseResult<Vec<FileItem>> {
    let lex = tokenize(source);
    let mut parser = Parser {
        src: source,
        tokens: lex.tokens,
        pos: 0,
        diagnostics: lex.diagnostics,
    };
    let items = parser.parse_file_items();
    ParseResult {
        value: items,
        diagnostics: parser.diagnostics,
        trivia: lex.trivia,
    }
}

#[must_use]
pub fn parse_query(source: &str) -> ParseResult<Option<Query>> {
    let lex = tokenize(source);
    let mut parser = Parser {
        src: source,
        tokens: lex.tokens,
        pos: 0,
        diagnostics: lex.diagnostics,
    };
    let query = parser.parse_query().ok();
    while parser.eat(&TokenKind::Semicolon) {}
    if !parser.at_eof() {
        let span = parser.current_span();
        parser.error(span, "unexpected trailing tokens after query");
    }
    ParseResult {
        value: query,
        diagnostics: parser.diagnostics,
        trivia: lex.trivia,
    }
}

struct Parser<'a> {
    src: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    diagnostics: Vec<Diagnostic>,
}

impl Parser<'_> {
    fn parse_file_items(&mut self) -> Vec<FileItem> {
        let mut items = Vec::new();
        while !self.at_eof() {
            while self.eat(&TokenKind::Semicolon) {}
            if self.at_eof() {
                break;
            }
            let start = self.current_span();
            let item = if self.at_keyword(Keyword::Model) {
                match self.parse_model_def() {
                    Ok(m) => FileItem::Model(Box::new(m)),
                    Err(()) => {
                        self.recover_to_item_boundary();
                        FileItem::Error(start.merge(self.prev_span()))
                    }
                }
            } else if self.at_keyword(Keyword::Macro) {
                match self.parse_macro_def() {
                    Ok(m) => FileItem::Macro(Box::new(m)),
                    Err(()) => {
                        self.recover_to_item_boundary();
                        FileItem::Error(start.merge(self.prev_span()))
                    }
                }
            } else if self.at_keyword(Keyword::Audit) {
                match self.parse_audit_def() {
                    Ok(a) => FileItem::Audit(Box::new(a)),
                    Err(()) => {
                        self.recover_to_item_boundary();
                        FileItem::Error(start.merge(self.prev_span()))
                    }
                }
            } else {
                match self.parse_statement() {
                    Ok(s) => FileItem::Statement(s),
                    Err(()) => {
                        self.recover_to_item_boundary();
                        FileItem::Error(start.merge(self.prev_span()))
                    }
                }
            };
            items.push(item);
            while self.eat(&TokenKind::Semicolon) {}
        }
        items
    }

    fn parse_model_def(&mut self) -> Result<ModelDef, ()> {
        let start = self.current_span();
        self.expect_keyword(Keyword::Model)?;
        self.expect(&TokenKind::LParen)?;
        let header = self.parse_model_header(start)?;
        self.expect(&TokenKind::RParen)?;
        let _ = self.eat(&TokenKind::Semicolon);

        let query = if matches!(
            self.peek_kind(),
            TokenKind::Keyword(Keyword::Select | Keyword::With | Keyword::Values)
                | TokenKind::LParen
        ) {
            Some(self.parse_query()?)
        } else {
            None
        };
        let end = self.prev_span();
        Ok(ModelDef {
            header,
            query,
            span: start.merge(end),
        })
    }

    fn parse_model_header(&mut self, start: Span) -> Result<ModelHeader, ()> {
        let mut name: Option<TableRef> = None;
        let mut kind: Option<ModelKind> = None;
        let mut storage: Option<StorageSpec> = None;
        let mut grain = Vec::new();
        let mut audits = Vec::new();
        let mut session = Vec::new();
        let mut raw_props = Vec::new();

        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            let key = self.parse_attr_ident()?;
            match key.value.to_ascii_lowercase().as_str() {
                "name" => {
                    name = Some(self.parse_table_ref()?);
                }
                "kind" => {
                    kind = Some(self.parse_model_kind()?);
                }
                "storage" => {
                    storage = Some(self.parse_storage_spec()?);
                }
                "grain" => {
                    grain = self.parse_ident_list_parens()?;
                }
                "audits" => {
                    audits = self.parse_expr_list_parens()?;
                }
                "session" => {
                    session = self.parse_kv_expr_parens()?;
                }
                _ => {
                    if self.eat(&TokenKind::LParen) {
                        let exprs = self.parse_comma_exprs_until_rparen()?;
                        let span = key.span.merge(self.prev_span());
                        raw_props.push((
                            key.clone(),
                            Expr::Function {
                                name: TableRef {
                                    parts: vec![key],
                                    span,
                                },
                                distinct: false,
                                args: exprs,
                                filter: None,
                                over: None,
                            },
                        ));
                    } else {
                        let _ = self.eat(&TokenKind::Eq);
                        let val = self.parse_expr()?;
                        raw_props.push((key, val));
                    }
                }
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        let end = self.current_span();
        let name = match name {
            Some(n) => n,
            None => {
                self.error(start.merge(end), "MODEL header is missing required `name`");
                return Err(());
            }
        };
        Ok(ModelHeader {
            name,
            kind: kind.unwrap_or(ModelKind::View),
            storage,
            grain,
            audits,
            session,
            raw_props,
            span: start.merge(end),
        })
    }

    fn parse_model_kind(&mut self) -> Result<ModelKind, ()> {
        let kind_ident = self.parse_attr_ident()?;
        match kind_ident.value.to_ascii_uppercase().as_str() {
            "VIEW" => Ok(ModelKind::View),
            "FULL" => Ok(ModelKind::Full),
            "SEED" => Ok(ModelKind::Seed),
            "EXTERNAL" => Ok(ModelKind::External),
            "INCREMENTAL_BY_TIME_RANGE" => {
                self.expect(&TokenKind::LParen)?;
                let mut time_column: Option<Ident> = None;
                let mut batch_size: Option<String> = None;
                let mut lookback: Option<u32> = None;
                while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    let key = self.parse_attr_ident()?;
                    match key.value.to_ascii_lowercase().as_str() {
                        "time_column" => time_column = Some(self.parse_attr_ident()?),
                        "batch_size" => batch_size = Some(self.parse_duration_or_value_str()?),
                        "lookback" => {
                            let num = self.parse_number_str()?;
                            lookback = num.parse::<u32>().ok();
                        }
                        _ => {
                            let _ = self.parse_duration_or_value_str()?;
                        }
                    }
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
                let time_column = match time_column {
                    Some(col) => col,
                    None => {
                        self.error(
                            kind_ident.span,
                            "INCREMENTAL_BY_TIME_RANGE requires `time_column`",
                        );
                        return Err(());
                    }
                };
                Ok(ModelKind::IncrementalByTimeRange {
                    time_column,
                    batch_size,
                    lookback,
                })
            }
            "INCREMENTAL_BY_UNIQUE_KEY" => {
                self.expect(&TokenKind::LParen)?;
                let mut unique_key = Vec::new();
                while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    let key = self.parse_attr_ident()?;
                    if key.value.eq_ignore_ascii_case("unique_key") {
                        unique_key = self.parse_ident_list_parens()?;
                    } else {
                        let _ = self.parse_expr()?;
                    }
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
                Ok(ModelKind::IncrementalByUniqueKey { unique_key })
            }
            "MATERIALIZED_VIEW" => {
                self.expect(&TokenKind::LParen)?;
                let mut refresh = "MANUAL".to_string();
                let mut partition_by = Vec::new();
                while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    let key = self.parse_attr_ident()?;
                    match key.value.to_ascii_lowercase().as_str() {
                        "refresh" => {
                            refresh = self.parse_attr_ident()?.value.to_ascii_uppercase();
                        }
                        "partition_by" => {
                            partition_by = self.parse_expr_list_parens()?;
                        }
                        _ => {
                            let _ = self.parse_expr()?;
                        }
                    }
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
                Ok(ModelKind::MaterializedView {
                    refresh,
                    partition_by,
                })
            }
            "SCD_TYPE_2" => {
                self.expect(&TokenKind::LParen)?;
                let mut unique_key = Vec::new();
                let mut updated_at = None;
                while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    let key = self.parse_attr_ident()?;
                    match key.value.to_ascii_lowercase().as_str() {
                        "unique_key" => unique_key = self.parse_ident_list_parens()?,
                        "updated_at" | "updated_at_name" => {
                            updated_at = Some(self.parse_attr_ident()?);
                        }
                        _ => {
                            let _ = self.parse_expr()?;
                        }
                    }
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RParen)?;
                Ok(ModelKind::ScdType2 {
                    unique_key,
                    updated_at,
                })
            }
            other => {
                self.error(kind_ident.span, format!("unknown MODEL kind `{other}`"));
                Err(())
            }
        }
    }

    fn parse_storage_spec(&mut self) -> Result<StorageSpec, ()> {
        let storage_ident = self.parse_attr_ident()?;
        match storage_ident.value.to_ascii_uppercase().as_str() {
            "DORIS" => {
                self.expect(&TokenKind::LParen)?;
                let spec = self.parse_doris_storage_body()?;
                self.expect(&TokenKind::RParen)?;
                Ok(StorageSpec::Doris(spec))
            }
            "ICEBERG" => {
                self.expect(&TokenKind::LParen)?;
                let spec = self.parse_iceberg_storage_body()?;
                self.expect(&TokenKind::RParen)?;
                Ok(StorageSpec::Iceberg(spec))
            }
            "HYBRID_TIERED" => {
                self.expect(&TokenKind::LParen)?;
                let spec = self.parse_hybrid_storage_body(storage_ident.span)?;
                self.expect(&TokenKind::RParen)?;
                Ok(StorageSpec::HybridTiered(Box::new(spec)))
            }
            other => {
                self.error(
                    storage_ident.span,
                    format!("unknown storage backend `{other}`"),
                );
                Err(())
            }
        }
    }

    fn parse_doris_storage_body(&mut self) -> Result<DorisStorageSpec, ()> {
        let mut spec = DorisStorageSpec::default();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            let key = self.parse_attr_ident()?;
            match key.value.to_ascii_lowercase().as_str() {
                "key" => {
                    spec.key_model = Some(self.parse_doris_key_model()?);
                }
                "partition_by" => {
                    spec.partition_by = Some(self.consume_raw_until_comma_or_rparen());
                }
                "distributed_by" => {
                    spec.distributed_by = Some(self.parse_doris_distribution()?);
                }
                "indexes" => {
                    self.expect(&TokenKind::LParen)?;
                    while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                        spec.indexes.push(self.parse_doris_index()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RParen)?;
                }
                "colocate_with" => {
                    let _ = self.eat(&TokenKind::Eq);
                    spec.colocate_with = Some(self.parse_string_or_ident()?);
                }
                "properties" => {
                    spec.properties = self.parse_properties_parens()?;
                }
                _ => {
                    let _ = self.consume_raw_until_comma_or_rparen();
                }
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok(spec)
    }

    fn parse_iceberg_storage_body(&mut self) -> Result<IcebergStorageSpec, ()> {
        let mut spec = IcebergStorageSpec::default();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            let key = self.parse_attr_ident()?;
            match key.value.to_ascii_lowercase().as_str() {
                "catalog" => {
                    let _ = self.eat(&TokenKind::Eq);
                    spec.catalog = Some(self.parse_attr_ident()?);
                }
                "partition_by" => {
                    spec.partition_by = self.parse_expr_list_parens()?;
                }
                "sort_order" => {
                    self.expect(&TokenKind::LParen)?;
                    while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                        spec.sort_order.push(self.parse_order_by_expr()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect(&TokenKind::RParen)?;
                }
                "properties" => {
                    spec.properties = self.parse_properties_parens()?;
                }
                _ => {
                    let _ = self.consume_raw_until_comma_or_rparen();
                }
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok(spec)
    }

    fn parse_hybrid_storage_body(&mut self, span: Span) -> Result<HybridStorageSpec, ()> {
        let mut watermark_column: Option<Ident> = None;
        let mut write_mode = HybridWriteMode::HotFirst;
        let mut offload_after: Option<String> = None;
        let mut retain_hot: Option<String> = None;
        let mut hot: Option<HotTierSpec> = None;
        let mut cold: Option<IcebergStorageSpec> = None;

        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            let key = self.parse_attr_ident()?;
            match key.value.to_ascii_lowercase().as_str() {
                "watermark_column" => {
                    watermark_column = Some(self.parse_attr_ident()?);
                }
                "write_mode" => {
                    let mode = self.parse_attr_ident()?;
                    write_mode = match mode.value.to_ascii_uppercase().as_str() {
                        "HOT_FIRST" => HybridWriteMode::HotFirst,
                        "COLD_FIRST" => HybridWriteMode::ColdFirst,
                        "DUAL_WRITE" => HybridWriteMode::DualWrite,
                        other => {
                            self.error(mode.span, format!("unknown hybrid write_mode `{other}`"));
                            return Err(());
                        }
                    };
                }
                "offload_after" => {
                    offload_after = Some(self.parse_duration_or_value_str()?);
                }
                "retain_hot" | "hot_window" => {
                    retain_hot = Some(self.parse_duration_or_value_str()?);
                }
                "hot" => {
                    let tier_kind = self.parse_attr_ident()?;
                    match tier_kind.value.to_ascii_uppercase().as_str() {
                        "DORIS" => {
                            self.expect(&TokenKind::LParen)?;
                            let doris = self.parse_doris_storage_body()?;
                            self.expect(&TokenKind::RParen)?;
                            hot = Some(HotTierSpec::Managed(doris));
                        }
                        "EXTERNAL" => {
                            self.expect(&TokenKind::LParen)?;
                            let mut table = None;
                            while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                                let k = self.parse_attr_ident()?;
                                if k.value.eq_ignore_ascii_case("table") {
                                    let _ = self.eat(&TokenKind::Eq);
                                    table = Some(self.parse_table_ref()?);
                                } else {
                                    let _ = self.parse_expr()?;
                                }
                                if !self.eat(&TokenKind::Comma) {
                                    break;
                                }
                            }
                            self.expect(&TokenKind::RParen)?;
                            let table = match table {
                                Some(t) => t,
                                None => {
                                    self.error(
                                        tier_kind.span,
                                        "hot EXTERNAL tier requires `table = ...`",
                                    );
                                    return Err(());
                                }
                            };
                            hot = Some(HotTierSpec::External { table });
                        }
                        other => {
                            self.error(
                                tier_kind.span,
                                format!("expected DORIS or EXTERNAL for hot tier, got `{other}`"),
                            );
                            return Err(());
                        }
                    }
                }
                "cold" => {
                    let tier_kind = self.parse_attr_ident()?;
                    if !tier_kind.value.eq_ignore_ascii_case("ICEBERG") {
                        self.error(tier_kind.span, "expected ICEBERG for cold tier");
                        return Err(());
                    }
                    self.expect(&TokenKind::LParen)?;
                    cold = Some(self.parse_iceberg_storage_body()?);
                    self.expect(&TokenKind::RParen)?;
                }
                _ => {
                    let _ = self.consume_raw_until_comma_or_rparen();
                }
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        let watermark_column = match watermark_column {
            Some(w) => w,
            None => {
                self.error(span, "HYBRID_TIERED requires `watermark_column`");
                return Err(());
            }
        };
        let hot = match hot {
            Some(h) => h,
            None => {
                self.error(span, "HYBRID_TIERED requires `hot` tier specification");
                return Err(());
            }
        };
        let cold = match cold {
            Some(c) => c,
            None => {
                self.error(span, "HYBRID_TIERED requires `cold` tier specification");
                return Err(());
            }
        };

        Ok(HybridStorageSpec {
            watermark_column,
            write_mode,
            offload_after,
            retain_hot,
            hot,
            cold,
        })
    }

    fn parse_doris_key_model(&mut self) -> Result<DorisKeyModel, ()> {
        let key_type_tok = self.parse_attr_ident()?;
        let key_type = match key_type_tok.value.to_ascii_uppercase().as_str() {
            "DUPLICATE" => DorisKeyType::Duplicate,
            "UNIQUE" => DorisKeyType::Unique,
            "AGGREGATE" => DorisKeyType::Aggregate,
            other => {
                self.error(
                    key_type_tok.span,
                    format!("expected DUPLICATE, UNIQUE, or AGGREGATE key, got `{other}`"),
                );
                return Err(());
            }
        };
        let _ = self.eat_keyword(Keyword::Key);
        let columns = self.parse_ident_list_parens()?;
        Ok(DorisKeyModel { key_type, columns })
    }

    fn parse_doris_distribution(&mut self) -> Result<DorisDistribution, ()> {
        if self.eat_keyword(Keyword::Hash) {
            let columns = self.parse_ident_list_parens()?;
            let buckets = if self.eat_keyword(Keyword::Buckets) {
                self.parse_doris_buckets()?
            } else {
                DorisBuckets::Auto
            };
            Ok(DorisDistribution::Hash { columns, buckets })
        } else if self.eat_keyword(Keyword::Random) {
            let buckets = if self.eat_keyword(Keyword::Buckets) {
                self.parse_doris_buckets()?
            } else {
                DorisBuckets::Auto
            };
            Ok(DorisDistribution::Random { buckets })
        } else {
            let span = self.current_span();
            self.error(
                span,
                "expected `HASH(...)` or `RANDOM` after DISTRIBUTED BY",
            );
            Err(())
        }
    }

    fn parse_doris_buckets(&mut self) -> Result<DorisBuckets, ()> {
        if self.eat_keyword(Keyword::Auto) {
            Ok(DorisBuckets::Auto)
        } else if let TokenKind::Ident(s) = self.peek_kind() {
            if s.starts_with("${") && s.ends_with('}') {
                let tpl = s.clone();
                self.advance();
                return Ok(DorisBuckets::Template(tpl));
            }
            let span = self.current_span();
            self.error(span, "expected integer bucket count, AUTO, or `${VAR}`");
            Err(())
        } else {
            let n = self.parse_number_str()?;
            let count = n.parse::<u32>().map_err(|_| {
                self.error(self.prev_span(), "expected integer bucket count or AUTO");
            })?;
            Ok(DorisBuckets::Count(count))
        }
    }

    fn parse_doris_index(&mut self) -> Result<DorisIndex, ()> {
        self.expect_keyword(Keyword::Index)?;
        let name = self.parse_attr_ident()?;
        let columns = self.parse_ident_list_parens()?;
        let mut using = None;
        if self.eat_keyword(Keyword::Using) {
            using = Some(self.parse_attr_ident()?.value.to_ascii_uppercase());
        }
        let mut properties = Vec::new();
        if self.eat_keyword(Keyword::Properties) {
            properties = self.parse_properties_parens()?;
        }
        Ok(DorisIndex {
            name,
            columns,
            using,
            properties,
        })
    }

    fn parse_macro_def(&mut self) -> Result<MacroDef, ()> {
        let start = self.current_span();
        self.expect_keyword(Keyword::Macro)?;
        let name = self.parse_attr_ident()?;
        let params = if self.eat(&TokenKind::LParen) {
            let mut ps = Vec::new();
            while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                ps.push(self.parse_attr_ident()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen)?;
            ps
        } else {
            Vec::new()
        };
        self.expect_keyword(Keyword::As)?;
        let body = self.parse_expr()?;
        let end = self.prev_span();
        Ok(MacroDef {
            name,
            params,
            body,
            span: start.merge(end),
        })
    }

    fn parse_audit_def(&mut self) -> Result<AuditDef, ()> {
        let start = self.current_span();
        self.expect_keyword(Keyword::Audit)?;
        self.expect(&TokenKind::LParen)?;
        let mut name: Option<Ident> = None;
        let mut args = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            let key = self.parse_attr_ident()?;
            match key.value.to_ascii_lowercase().as_str() {
                "name" => name = Some(self.parse_attr_ident()?),
                "args" => args = self.parse_ident_list_parens()?,
                _ => {
                    let _ = self.parse_expr()?;
                }
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        let _ = self.eat(&TokenKind::Semicolon);
        let query = self.parse_query()?;
        let end = self.prev_span();
        let name = match name {
            Some(n) => n,
            None => {
                self.error(start, "AUDIT header requires `name`");
                return Err(());
            }
        };
        Ok(AuditDef {
            name,
            args,
            query,
            span: start.merge(end),
        })
    }

    fn parse_admin_ddl(&mut self, start: Span) -> Statement {
        while !matches!(self.peek_kind(), TokenKind::Semicolon | TokenKind::Eof) {
            self.advance();
        }
        let end = if self.prev_span().end >= start.start {
            self.prev_span()
        } else {
            start
        };
        let sql = self.src[start.start as usize..end.end as usize]
            .trim()
            .to_string();
        Statement::AdminDdl {
            sql,
            span: start.merge(end),
        }
    }

    fn is_admin_create_target(&self) -> bool {
        self.at_keyword(Keyword::Index)
            || (self.at_keyword(Keyword::External)
                && !matches!(
                    self.peek_kind_at(1),
                    Some(TokenKind::Keyword(Keyword::Table))
                ))
            || matches!(
                self.peek_kind(),
                TokenKind::Ident(s) if matches!(
                    s.to_ascii_uppercase().as_str(),
                    "DATABASE"
                        | "SCHEMA"
                        | "CATALOG"
                        | "RESOURCE"
                        | "WORKLOAD"
                        | "STORAGE"
                        | "USER"
                        | "ROLE"
                        | "REPOSITORY"
                        | "POLICY"
                        | "FUNCTION"
                )
            )
    }

    fn is_alter_table_branch(&self) -> bool {
        if !matches!(
            self.peek_kind_at(1),
            Some(TokenKind::Keyword(Keyword::Table))
        ) {
            return false;
        }
        let mut idx = 2usize;
        if !matches!(
            self.peek_kind_at(idx),
            Some(TokenKind::Ident(_) | TokenKind::QuotedIdent { .. } | TokenKind::Keyword(_))
        ) {
            return false;
        }
        idx += 1;
        while matches!(self.peek_kind_at(idx), Some(TokenKind::Dot)) {
            idx += 1;
            if matches!(
                self.peek_kind_at(idx),
                Some(TokenKind::Ident(_) | TokenKind::QuotedIdent { .. } | TokenKind::Keyword(_))
            ) {
                idx += 1;
            } else {
                break;
            }
        }
        match self.peek_kind_at(idx) {
            Some(TokenKind::Keyword(Keyword::Create)) => {
                let next_idx = if matches!(
                    self.peek_kind_at(idx + 1),
                    Some(TokenKind::Keyword(Keyword::Or))
                ) && matches!(
                    self.peek_kind_at(idx + 2),
                    Some(TokenKind::Keyword(Keyword::Replace))
                ) {
                    idx + 3
                } else {
                    idx + 1
                };
                matches!(
                    self.peek_kind_at(next_idx),
                    Some(TokenKind::Keyword(Keyword::Branch | Keyword::Tag))
                )
            }
            Some(TokenKind::Keyword(Keyword::Replace | Keyword::Drop)) => matches!(
                self.peek_kind_at(idx + 1),
                Some(TokenKind::Keyword(Keyword::Branch | Keyword::Tag))
            ),
            Some(TokenKind::Ident(s)) if s.eq_ignore_ascii_case("FAST") => matches!(
                self.peek_kind_at(idx + 1),
                Some(TokenKind::Ident(s2)) if s2.eq_ignore_ascii_case("FORWARD")
            ),
            _ => false,
        }
    }

    fn parse_statement(&mut self) -> Result<Statement, ()> {
        let start = self.current_span();
        if self.at_keyword(Keyword::Create) {
            return self.parse_create_statement();
        }
        if self.at_keyword(Keyword::Insert) {
            return Ok(Statement::Insert(Box::new(self.parse_insert()?)));
        }
        if self.at_keyword(Keyword::Refresh) {
            return Ok(Statement::RefreshMaterializedView(Box::new(
                self.parse_refresh_mv()?,
            )));
        }
        if self.at_keyword(Keyword::Alter) {
            if self.is_alter_table_branch() {
                return Ok(Statement::AlterTableBranch(Box::new(
                    self.parse_alter_table_branch()?,
                )));
            }
            return Ok(self.parse_admin_ddl(start));
        }
        if self.at_keyword(Keyword::Drop)
            || matches!(
                self.peek_kind(),
                TokenKind::Ident(s) if matches!(
                    s.to_ascii_uppercase().as_str(),
                    "GRANT"
                        | "REVOKE"
                        | "SET"
                        | "USE"
                        | "SWITCH"
                        | "SHOW"
                        | "KILL"
                        | "TRUNCATE"
                        | "ADMIN"
                        | "UPDATE"
                        | "DELETE"
                        | "MERGE"
                        | "WARM"
                        | "CANCEL"
                )
            )
        {
            return Ok(self.parse_admin_ddl(start));
        }
        let query = self.parse_query()?;
        Ok(Statement::Query(Box::new(query)))
    }

    fn parse_create_statement(&mut self) -> Result<Statement, ()> {
        let start = self.current_span();
        self.expect_keyword(Keyword::Create)?;
        let or_replace = if self.eat_keyword(Keyword::Or) {
            self.expect_keyword(Keyword::Replace)?;
            true
        } else {
            false
        };

        if !or_replace && self.eat_keyword(Keyword::Materialized) {
            self.expect_keyword(Keyword::View)?;
            return Ok(Statement::CreateMaterializedView(Box::new(
                self.parse_create_mv(start)?,
            )));
        }

        if self.eat_keyword(Keyword::View) {
            return Ok(Statement::CreateView(Box::new(
                self.parse_create_view(start, or_replace)?,
            )));
        }

        if !or_replace && self.is_admin_create_target() {
            return Ok(self.parse_admin_ddl(start));
        }

        Ok(Statement::CreateTable(Box::new(
            self.parse_create_table_after_create(start)?,
        )))
    }

    fn parse_create_view(&mut self, start: Span, or_replace: bool) -> Result<CreateViewStmt, ()> {
        let if_not_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let name = self.parse_table_ref()?;
        let columns = if self.at(&TokenKind::LParen) {
            self.parse_ident_list_parens()?
        } else {
            Vec::new()
        };
        self.expect_keyword(Keyword::As)?;
        let query = self.parse_query()?;
        let end = self.prev_span();
        Ok(CreateViewStmt {
            or_replace,
            if_not_exists,
            name,
            columns,
            query,
            span: start.merge(end),
        })
    }

    fn parse_create_mv(&mut self, start: Span) -> Result<CreateMvStmt, ()> {
        let if_not_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let name = self.parse_table_ref()?;
        if self.at(&TokenKind::LParen) {
            let _ = self.parse_ident_list_parens()?;
        }

        let build_mode = if self.eat_keyword(Keyword::Build) {
            Some(self.parse_attr_ident()?.value.to_ascii_uppercase())
        } else {
            None
        };

        let mut refresh_policy = None;
        let mut refresh_trigger = None;
        if self.eat_keyword(Keyword::Refresh) {
            if self.eat_keyword(Keyword::Complete) {
                refresh_policy = Some("COMPLETE".to_string());
            } else if self.eat_keyword(Keyword::Auto) {
                refresh_policy = Some("AUTO".to_string());
            }
            if self.eat_keyword(Keyword::Manual) {
                refresh_trigger = Some("MANUAL".to_string());
            } else if self.eat_keyword(Keyword::On) {
                if self.eat_keyword(Keyword::Manual) {
                    refresh_trigger = Some("ON MANUAL".to_string());
                } else if self.is_ident_named("COMMIT") {
                    self.advance();
                    refresh_trigger = Some("ON COMMIT".to_string());
                } else if self.is_ident_named("SCHEDULE") {
                    self.advance();
                    if !self.is_ident_named("EVERY") {
                        let span = self.current_span();
                        let got = self.peek_kind().describe();
                        self.error(
                            span,
                            format!("expected `EVERY` after `ON SCHEDULE`, found {got}"),
                        );
                        return Err(());
                    }
                    self.advance();
                    let interval = self.parse_number_str()?;
                    if interval.parse::<u64>().is_err() {
                        self.error(
                            self.prev_span(),
                            format!("expected integer schedule interval, found `{interval}`"),
                        );
                        return Err(());
                    }
                    let unit = self.parse_attr_ident()?.value.to_ascii_uppercase();
                    if !matches!(
                        unit.as_str(),
                        "SECOND" | "MINUTE" | "HOUR" | "DAY" | "WEEK" | "MONTH" | "YEAR"
                    ) {
                        self.error(
                            self.prev_span(),
                            format!(
                                "expected schedule unit (SECOND, MINUTE, HOUR, DAY, WEEK, MONTH, YEAR), found `{unit}`"
                            ),
                        );
                        return Err(());
                    }
                    let mut trigger = format!("ON SCHEDULE EVERY {interval} {unit}");
                    if self.is_ident_named("STARTS") {
                        self.advance();
                        let span = self.current_span();
                        let ts = match self.peek_kind().clone() {
                            TokenKind::StringLit(s) => {
                                self.advance();
                                s
                            }
                            other => {
                                self.error(
                                    span,
                                    format!(
                                        "expected string literal after `STARTS`, found {}",
                                        other.describe()
                                    ),
                                );
                                return Err(());
                            }
                        };
                        let escaped_ts = ts.replace('\'', "''");
                        trigger.push_str(&format!(" STARTS '{escaped_ts}'"));
                    }
                    refresh_trigger = Some(trigger);
                } else {
                    let span = self.current_span();
                    let got = self.peek_kind().describe();
                    self.error(
                        span,
                        format!(
                            "expected `MANUAL`, `COMMIT`, or `SCHEDULE` after `ON`, found {got}"
                        ),
                    );
                    return Err(());
                }
            }
        }

        let mut doris = DorisStorageSpec::default();
        let mut has_storage = false;
        let mut partition_by = None;

        while !self.at_eof()
            && !self.at_keyword(Keyword::As)
            && !self.at_keyword(Keyword::Select)
            && !self.at_keyword(Keyword::With)
        {
            if self.at_keyword(Keyword::Duplicate) || self.at_keyword(Keyword::Key) {
                has_storage = true;
                let _ = self.eat_keyword(Keyword::Duplicate);
                self.expect_keyword(Keyword::Key)?;
                let cols = self.parse_ident_list_parens()?;
                doris.key_model = Some(DorisKeyModel {
                    key_type: DorisKeyType::Duplicate,
                    columns: cols,
                });
            } else if self.is_ident_named("COMMENT") {
                self.advance();
                let _ = self.parse_string_or_ident();
            } else if self.eat_keyword(Keyword::Partition) {
                self.expect_keyword(Keyword::By)?;
                partition_by = Some(self.consume_balanced_clause());
            } else if self.eat_keyword(Keyword::Distributed) {
                has_storage = true;
                self.expect_keyword(Keyword::By)?;
                doris.distributed_by = Some(self.parse_doris_distribution()?);
            } else if self.at_keyword(Keyword::Index) {
                has_storage = true;
                doris.indexes.push(self.parse_doris_index()?);
            } else if self.eat_keyword(Keyword::Properties) {
                has_storage = true;
                doris.properties = self.parse_properties_parens()?;
            } else {
                break;
            }
        }

        let _ = self.eat_keyword(Keyword::As);
        let query = self.parse_query()?;
        let end = self.prev_span();

        Ok(CreateMvStmt {
            if_not_exists,
            name,
            build_mode,
            refresh_policy,
            refresh_trigger,
            partition_by,
            storage: if has_storage { Some(doris) } else { None },
            query,
            span: start.merge(end),
        })
    }

    fn parse_insert(&mut self) -> Result<InsertStmt, ()> {
        let start = self.current_span();
        self.expect_keyword(Keyword::Insert)?;
        let overwrite = if self.eat_keyword(Keyword::Overwrite) {
            self.expect_keyword(Keyword::Table)?;
            true
        } else {
            self.expect_keyword(Keyword::Into)?;
            false
        };

        let table = self.parse_table_ref()?;
        let branch = self.parse_optional_branch()?;

        let mut partitions = Vec::new();
        if self.eat_keyword(Keyword::Partition) || self.eat_keyword(Keyword::Partitions) {
            self.expect(&TokenKind::LParen)?;
            if !self.eat(&TokenKind::Star) {
                while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    partitions.push(self.parse_attr_ident()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect(&TokenKind::RParen)?;
        }

        let label = if self.at_keyword(Keyword::With)
            && matches!(
                self.peek_kind_at(1),
                Some(TokenKind::Keyword(Keyword::Label))
            ) {
            self.advance();
            self.advance();
            Some(self.parse_attr_ident()?)
        } else {
            None
        };

        let columns = if self.at(&TokenKind::LParen)
            && !matches!(
                self.peek_kind_at(1),
                Some(TokenKind::Keyword(
                    Keyword::Select | Keyword::With | Keyword::Values
                ))
            ) {
            self.parse_ident_list_parens()?
        } else {
            Vec::new()
        };

        let source = self.parse_query()?;
        let end = self.prev_span();
        Ok(InsertStmt {
            overwrite,
            table,
            branch,
            partitions,
            label,
            columns,
            source,
            span: start.merge(end),
        })
    }

    fn parse_refresh_mv(&mut self) -> Result<RefreshMvStmt, ()> {
        let start = self.current_span();
        self.expect_keyword(Keyword::Refresh)?;
        self.expect_keyword(Keyword::Materialized)?;
        self.expect_keyword(Keyword::View)?;
        let name = self.parse_table_ref()?;

        let mut partitions = Vec::new();
        let mut policy = None;
        if self.eat_keyword(Keyword::Partitions) || self.eat_keyword(Keyword::Partition) {
            partitions = self.parse_ident_list_parens()?;
        } else if self.eat_keyword(Keyword::Complete) {
            policy = Some("COMPLETE".to_string());
        } else if self.eat_keyword(Keyword::Auto) {
            policy = Some("AUTO".to_string());
        }

        let end = self.prev_span();
        Ok(RefreshMvStmt {
            name,
            partitions,
            policy,
            span: start.merge(end),
        })
    }

    fn parse_alter_table_branch(&mut self) -> Result<AlterTableBranchStmt, ()> {
        let start = self.current_span();
        self.expect_keyword(Keyword::Alter)?;
        self.expect_keyword(Keyword::Table)?;
        let table = self.parse_table_ref()?;

        let mut if_not_exists = false;
        let mut if_exists = false;
        let mut target_ref = None;
        let op = if self.eat_keyword(Keyword::Create) {
            let is_replace = if self.eat_keyword(Keyword::Or) {
                self.expect_keyword(Keyword::Replace)?;
                true
            } else {
                false
            };
            let is_branch = if self.eat_keyword(Keyword::Branch) {
                true
            } else {
                self.expect_keyword(Keyword::Tag)?;
                false
            };
            if self.eat_keyword(Keyword::If) {
                self.expect_keyword(Keyword::Not)?;
                self.expect_keyword(Keyword::Exists)?;
                if_not_exists = true;
            }
            match (is_branch, is_replace) {
                (true, false) => BranchOp::CreateBranch,
                (true, true) => BranchOp::ReplaceBranch,
                (false, false) => BranchOp::CreateTag,
                (false, true) => BranchOp::ReplaceTag,
            }
        } else if self.eat_keyword(Keyword::Replace) {
            let is_branch = if self.eat_keyword(Keyword::Branch) {
                true
            } else {
                self.expect_keyword(Keyword::Tag)?;
                false
            };
            if is_branch {
                BranchOp::ReplaceBranch
            } else {
                BranchOp::ReplaceTag
            }
        } else if self.eat_keyword(Keyword::Drop) {
            let is_branch = if self.eat_keyword(Keyword::Branch) {
                true
            } else {
                self.expect_keyword(Keyword::Tag)?;
                false
            };
            if self.eat_keyword(Keyword::If) {
                self.expect_keyword(Keyword::Exists)?;
                if_exists = true;
            }
            if is_branch {
                BranchOp::DropBranch
            } else {
                BranchOp::DropTag
            }
        } else if self.eat_ident_ci("FAST") {
            self.expect_ident_ci("FORWARD")?;
            BranchOp::FastForward
        } else {
            let span = self.current_span();
            self.error(
                span,
                "expected CREATE, REPLACE, DROP, or FAST FORWARD after ALTER TABLE",
            );
            return Err(());
        };

        let ref_name = if op == BranchOp::FastForward {
            let r = self.parse_branch_ref_ident()?;
            self.expect_ident_ci("TO")?;
            target_ref = Some(self.parse_branch_ref_ident()?);
            r
        } else {
            self.parse_attr_ident()?
        };
        while !matches!(self.peek_kind(), TokenKind::Semicolon | TokenKind::Eof) {
            self.advance();
        }
        let end = self.prev_span();
        Ok(AlterTableBranchStmt {
            table,
            op,
            if_not_exists,
            if_exists,
            ref_name,
            target_ref,
            span: start.merge(end),
        })
    }

    fn parse_create_table_after_create(&mut self, start: Span) -> Result<CreateTableStmt, ()> {
        let external = self.eat_keyword(Keyword::External);
        self.expect_keyword(Keyword::Table)?;
        let if_not_exists = if self.eat_keyword(Keyword::If) {
            self.expect_keyword(Keyword::Not)?;
            self.expect_keyword(Keyword::Exists)?;
            true
        } else {
            false
        };
        let name = self.parse_table_ref()?;

        let mut columns = Vec::new();
        let mut doris = DorisStorageSpec::default();
        let mut iceberg = IcebergStorageSpec::default();
        let mut is_iceberg_ddl = false;
        let mut has_storage = false;

        if self.eat(&TokenKind::LParen) {
            while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                if self.at_keyword(Keyword::Index) {
                    has_storage = true;
                    doris.indexes.push(self.parse_doris_index()?);
                } else {
                    columns.push(self.parse_column_def()?);
                }
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen)?;
        }

        while !matches!(self.peek_kind(), TokenKind::Semicolon | TokenKind::Eof) {
            if self.at_keyword(Keyword::Duplicate)
                || self.at_keyword(Keyword::Unique)
                || self.at_keyword(Keyword::Aggregate)
            {
                has_storage = true;
                doris.key_model = Some(self.parse_doris_key_model()?);
            } else if self.eat_keyword(Keyword::Distributed) {
                has_storage = true;
                self.expect_keyword(Keyword::By)?;
                doris.distributed_by = Some(self.parse_doris_distribution()?);
            } else if self.eat_keyword(Keyword::Partition) {
                has_storage = true;
                self.expect_keyword(Keyword::By)?;
                if self.at_keyword(Keyword::Range) || self.at_keyword(Keyword::List) {
                    doris.partition_by = Some(self.consume_balanced_clause());
                } else {
                    is_iceberg_ddl = true;
                    iceberg.partition_by = self.parse_expr_list_parens()?;
                }
            } else if self.eat_keyword(Keyword::Properties) {
                has_storage = true;
                let props = self.parse_properties_parens()?;
                if is_iceberg_ddl {
                    iceberg.properties = props;
                } else {
                    doris.properties = props;
                }
            } else if self.at_keyword(Keyword::Index) {
                has_storage = true;
                doris.indexes.push(self.parse_doris_index()?);
            } else {
                // Skip ENGINE=..., COMMENT '...', etc.
                self.advance();
            }
        }

        let storage = if !has_storage {
            None
        } else if is_iceberg_ddl {
            Some(StorageSpec::Iceberg(iceberg))
        } else {
            Some(StorageSpec::Doris(doris))
        };

        let end = self.prev_span();
        Ok(CreateTableStmt {
            external,
            if_not_exists,
            name,
            columns,
            storage,
            span: start.merge(end),
        })
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef, ()> {
        let name = self.parse_attr_ident()?;
        let mut type_parts = Vec::new();
        let mut agg_type = None;
        let mut nullable = None;
        let mut default_expr = None;
        let mut comment = None;
        let mut depth = 0usize;

        while !self.at_eof() {
            if depth == 0 && matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RParen) {
                break;
            }
            if depth == 0 && self.at_keyword(Keyword::Not) {
                self.advance();
                if self.eat_keyword(Keyword::Null) {
                    nullable = Some(false);
                    continue;
                }
            }
            if depth == 0 && self.eat_keyword(Keyword::Null) {
                nullable = Some(true);
                continue;
            }
            if depth == 0 && self.eat_keyword(Keyword::Default) {
                let mut parts = Vec::new();
                if matches!(self.peek_kind(), TokenKind::LParen) {
                    parts.extend(self.consume_balanced_parens());
                } else {
                    parts.push(self.token_raw_text());
                    self.advance();
                    if matches!(self.peek_kind(), TokenKind::LParen) {
                        parts.extend(self.consume_balanced_parens());
                    }
                }
                default_expr = Some(format_type_tokens(&parts));
                continue;
            }
            if depth == 0 && self.is_doris_agg_keyword() {
                agg_type = Some(self.token_raw_text().to_ascii_uppercase());
                self.advance();
                continue;
            }
            if depth == 0 && self.is_ident_named("COMMENT") {
                self.advance();
                if let TokenKind::StringLit(s) = self.peek_kind().clone() {
                    self.advance();
                    comment = Some(s);
                    continue;
                }
            }
            match self.peek_kind() {
                TokenKind::LParen => {
                    depth += 1;
                    type_parts.push("(".to_string());
                    self.advance();
                }
                TokenKind::RParen => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    type_parts.push(")".to_string());
                    self.advance();
                }
                TokenKind::Lt => {
                    depth += 1;
                    type_parts.push("<".to_string());
                    self.advance();
                }
                TokenKind::Gt => {
                    depth = depth.saturating_sub(1);
                    type_parts.push(">".to_string());
                    self.advance();
                }
                _ => {
                    type_parts.push(self.token_raw_text());
                    self.advance();
                }
            }
        }

        Ok(ColumnDef {
            name,
            data_type: format_type_tokens(&type_parts),
            agg_type,
            nullable,
            default_expr,
            comment,
        })
    }

    fn is_doris_agg_keyword(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::Ident(s)
                if matches!(
                    s.to_ascii_uppercase().as_str(),
                    "SUM"
                        | "MAX"
                        | "MIN"
                        | "REPLACE"
                        | "REPLACE_IF_NOT_NULL"
                        | "HLL_UNION"
                        | "BITMAP_UNION"
                        | "QUANTILE_UNION"
                )
        ) || self.at_keyword(Keyword::Replace)
    }

    fn parse_query(&mut self) -> Result<Query, ()> {
        let start = self.current_span();
        let mut with = Vec::new();
        if self.eat_keyword(Keyword::With) {
            let _ = self.eat_keyword(Keyword::Recursive);
            loop {
                let cte_name = self.parse_attr_ident()?;
                let columns = if self.at(&TokenKind::LParen) {
                    self.parse_ident_list_parens()?
                } else {
                    Vec::new()
                };
                self.expect_keyword(Keyword::As)?;
                self.expect(&TokenKind::LParen)?;
                let cte_query = self.parse_query()?;
                self.expect(&TokenKind::RParen)?;
                with.push(Cte {
                    name: cte_name,
                    columns,
                    query: cte_query,
                });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let body = self.parse_set_expr()?;

        let mut order_by = Vec::new();
        if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            loop {
                order_by.push(self.parse_order_by_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let limit = if self.eat_keyword(Keyword::Limit) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let offset = if self.eat_keyword(Keyword::Offset) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let end = self.prev_span();
        Ok(Query {
            with,
            body,
            order_by,
            limit,
            offset,
            span: start.merge(end),
        })
    }

    fn parse_set_expr(&mut self) -> Result<SetExpr, ()> {
        let mut left = self.parse_set_factor()?;
        while let Some(op) = self.peek_set_operator() {
            self.advance();
            let all = self.eat_keyword(Keyword::All);
            let _ = self.eat_keyword(Keyword::Distinct);
            let right = self.parse_set_factor()?;
            left = SetExpr::SetOp {
                op,
                all,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn peek_set_operator(&self) -> Option<SetOperator> {
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Union) => Some(SetOperator::Union),
            TokenKind::Keyword(Keyword::Intersect) => Some(SetOperator::Intersect),
            TokenKind::Keyword(Keyword::Except) => Some(SetOperator::Except),
            _ => None,
        }
    }

    fn parse_set_factor(&mut self) -> Result<SetExpr, ()> {
        if self.eat_keyword(Keyword::Values) {
            let mut rows = Vec::new();
            loop {
                self.expect(&TokenKind::LParen)?;
                rows.push(self.parse_comma_exprs_until_rparen()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            return Ok(SetExpr::Values(rows));
        }

        if self.eat(&TokenKind::LParen) {
            let inner = self.parse_set_expr()?;
            self.expect(&TokenKind::RParen)?;
            return Ok(inner);
        }

        Ok(SetExpr::Select(Box::new(self.parse_select()?)))
    }

    fn parse_select(&mut self) -> Result<Select, ()> {
        self.expect_keyword(Keyword::Select)?;
        let hints = self.consume_hints();
        let distinct = self.eat_keyword(Keyword::Distinct);
        let _ = self.eat_keyword(Keyword::All);

        let mut projection = Vec::new();
        loop {
            projection.push(self.parse_select_item()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        let mut from = Vec::new();
        if self.eat_keyword(Keyword::From) {
            loop {
                from.push(self.parse_table_with_joins()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let where_clause = if self.eat_keyword(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.eat_keyword(Keyword::Group) {
            self.expect_keyword(Keyword::By)?;
            if self.eat_keyword(Keyword::All) {
                // Doris `GROUP BY ALL`
            } else {
                loop {
                    group_by.push(self.parse_expr()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
        }

        let having = if self.eat_keyword(Keyword::Having) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let qualify = if self.eat_keyword(Keyword::Qualify) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok(Select {
            hints,
            distinct,
            projection,
            from,
            where_clause,
            group_by,
            having,
            qualify,
        })
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, ()> {
        if self.eat(&TokenKind::Star) {
            return Ok(SelectItem::Wildcard);
        }
        let expr = self.parse_expr()?;
        if let Expr::CompoundIdent(parts) = &expr {
            if parts.last().is_some_and(|id| id.value == "*") && parts.len() > 1 {
                let mut prefix = parts.clone();
                prefix.pop();
                let span = prefix
                    .first()
                    .unwrap()
                    .span
                    .merge(prefix.last().unwrap().span);
                return Ok(SelectItem::QualifiedWildcard(TableRef {
                    parts: prefix,
                    span,
                }));
            }
        }
        let alias = self.parse_optional_alias(true)?;
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_table_with_joins(&mut self) -> Result<TableWithJoins, ()> {
        let relation = self.parse_table_factor()?;
        let mut lateral_views = Vec::new();
        while self.eat_keyword(Keyword::Lateral) {
            self.expect_keyword(Keyword::View)?;
            let _ = self.eat_keyword(Keyword::Outer);
            let function = self.parse_expr()?;
            let table_alias = if !self.at_keyword(Keyword::As) {
                Some(self.parse_attr_ident()?)
            } else {
                None
            };
            let mut column_aliases = Vec::new();
            if self.eat_keyword(Keyword::As) {
                loop {
                    column_aliases.push(self.parse_attr_ident()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            lateral_views.push(LateralView {
                function,
                table_alias,
                column_aliases,
            });
        }

        let mut joins = Vec::new();
        while let Some(kind) = self.peek_join_kind() {
            joins.push(self.parse_join(kind)?);
        }

        Ok(TableWithJoins {
            relation,
            lateral_views,
            joins,
        })
    }

    fn parse_table_factor(&mut self) -> Result<TableFactor, ()> {
        if self.eat(&TokenKind::LParen) {
            let subquery = self.parse_query()?;
            self.expect(&TokenKind::RParen)?;
            let alias = self.parse_optional_alias(false)?;
            return Ok(TableFactor::Derived {
                subquery: Box::new(subquery),
                alias,
            });
        }

        let name = self.parse_table_ref()?;
        let branch = self.parse_optional_branch()?;

        let time_travel = if self.eat_keyword(Keyword::For) {
            if self.eat_keyword(Keyword::Version) {
                self.expect_keyword(Keyword::As)?;
                self.expect_keyword(Keyword::Of)?;
                Some(Box::new(TimeTravel::Version(self.parse_expr()?)))
            } else if self.eat_keyword(Keyword::Time) {
                self.expect_keyword(Keyword::As)?;
                self.expect_keyword(Keyword::Of)?;
                Some(Box::new(TimeTravel::Timestamp(self.parse_expr()?)))
            } else {
                let span = self.current_span();
                self.error(span, "expected VERSION or TIME after FOR");
                return Err(());
            }
        } else {
            None
        };

        let alias = self.parse_optional_alias(false)?;
        Ok(TableFactor::Table {
            name,
            branch,
            time_travel,
            alias,
        })
    }

    fn peek_join_kind(&self) -> Option<JoinKind> {
        match self.peek_kind() {
            TokenKind::Keyword(
                Keyword::Join
                | Keyword::Inner
                | Keyword::Left
                | Keyword::Right
                | Keyword::Full
                | Keyword::Cross
                | Keyword::Asof,
            ) => Some(JoinKind::Inner),
            _ => None,
        }
    }

    fn parse_join(&mut self, _: JoinKind) -> Result<Join, ()> {
        let kind = if self.eat_keyword(Keyword::Cross) {
            self.expect_keyword(Keyword::Join)?;
            JoinKind::Cross
        } else if self.eat_keyword(Keyword::Asof) {
            if self.eat_keyword(Keyword::Left) {
                let _ = self.eat_keyword(Keyword::Outer);
                self.expect_keyword(Keyword::Join)?;
                JoinKind::AsofLeft
            } else {
                let _ = self.eat_keyword(Keyword::Inner);
                self.expect_keyword(Keyword::Join)?;
                JoinKind::AsofInner
            }
        } else if self.eat_keyword(Keyword::Inner) {
            let k = if self.eat_keyword(Keyword::Asof) {
                JoinKind::AsofInner
            } else {
                JoinKind::Inner
            };
            self.expect_keyword(Keyword::Join)?;
            k
        } else if self.eat_keyword(Keyword::Left) {
            let _ = self.eat_keyword(Keyword::Outer);
            let k = if self.eat_keyword(Keyword::Asof) {
                JoinKind::AsofLeft
            } else if self.eat_keyword(Keyword::Semi) {
                JoinKind::LeftSemi
            } else if self.eat_keyword(Keyword::Anti) {
                JoinKind::LeftAnti
            } else {
                JoinKind::Left
            };
            self.expect_keyword(Keyword::Join)?;
            k
        } else if self.eat_keyword(Keyword::Right) {
            let _ = self.eat_keyword(Keyword::Outer);
            let k = if self.eat_keyword(Keyword::Semi) {
                JoinKind::RightSemi
            } else if self.eat_keyword(Keyword::Anti) {
                JoinKind::RightAnti
            } else {
                JoinKind::Right
            };
            self.expect_keyword(Keyword::Join)?;
            k
        } else if self.eat_keyword(Keyword::Full) {
            let _ = self.eat_keyword(Keyword::Outer);
            self.expect_keyword(Keyword::Join)?;
            JoinKind::Full
        } else {
            self.expect_keyword(Keyword::Join)?;
            JoinKind::Inner
        };

        let hints = self.consume_hints();
        let relation = self.parse_table_factor()?;
        let constraint = if self.eat_keyword(Keyword::On) {
            Some(JoinConstraint::On(self.parse_expr()?))
        } else if self.eat_keyword(Keyword::Using) {
            Some(JoinConstraint::Using(self.parse_ident_list_parens()?))
        } else {
            None
        };

        Ok(Join {
            hints,
            kind,
            relation,
            constraint,
        })
    }

    fn parse_optional_alias(&mut self, allow_as_only_non_kw: bool) -> Result<Option<Ident>, ()> {
        if self.eat_keyword(Keyword::As) {
            return Ok(Some(self.parse_attr_ident()?));
        }
        match self.peek_kind() {
            TokenKind::Ident(_) | TokenKind::QuotedIdent { .. } => {
                let _ = allow_as_only_non_kw;
                Ok(Some(self.parse_ident()?))
            }
            TokenKind::Keyword(k) if k.is_non_reserved_ident() => {
                Ok(Some(self.parse_attr_ident()?))
            }
            _ => Ok(None),
        }
    }

    fn parse_order_by_expr(&mut self) -> Result<OrderByExpr, ()> {
        let expr = self.parse_expr()?;
        let asc = if self.eat_keyword(Keyword::Asc) {
            Some(true)
        } else if self.eat_keyword(Keyword::Desc) {
            Some(false)
        } else {
            None
        };
        let nulls_first = if self.eat_keyword(Keyword::Nulls) {
            if self.eat_keyword(Keyword::First) {
                Some(true)
            } else if self.eat_keyword(Keyword::Last) {
                Some(false)
            } else {
                None
            }
        } else {
            None
        };
        Ok(OrderByExpr {
            expr,
            asc,
            nulls_first,
        })
    }

    fn parse_expr(&mut self) -> Result<Expr, ()> {
        self.parse_expr_bp(0)
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr, ()> {
        let mut lhs = self.parse_prefix()?;

        loop {
            // Postfix subscript: `expr[index]`
            if self.eat(&TokenKind::LBracket) {
                let idx = self.parse_expr()?;
                self.expect(&TokenKind::RBracket)?;
                lhs = Expr::Subscript {
                    expr: Box::new(lhs),
                    index: Box::new(idx),
                };
                continue;
            }

            // Postfix Postgres/Snowflake cast: `expr::TYPE[(...)][[]]`
            if self.eat(&TokenKind::DoubleColon) {
                let head = self.parse_attr_ident()?.value;
                let mut data_type = head.clone();
                if head.eq_ignore_ascii_case("DOUBLE") && self.is_ident_named("PRECISION") {
                    self.advance();
                    data_type.push_str(" PRECISION");
                }
                if self.eat(&TokenKind::LParen) {
                    let params = self.consume_raw_until_rparen();
                    self.expect(&TokenKind::RParen)?;
                    data_type.push('(');
                    data_type.push_str(&params);
                    data_type.push(')');
                }
                if self.eat(&TokenKind::LBracket) {
                    self.expect(&TokenKind::RBracket)?;
                    data_type.push_str("[]");
                }
                lhs = Expr::Cast {
                    expr: Box::new(lhs),
                    data_type,
                    try_cast: false,
                };
                continue;
            }

            // `IS [NOT] NULL`
            if self.at_keyword(Keyword::Is) && 15 >= min_bp {
                self.advance();
                let negated = self.eat_keyword(Keyword::Not);
                self.expect_keyword(Keyword::Null)?;
                lhs = Expr::IsNull {
                    expr: Box::new(lhs),
                    negated,
                };
                continue;
            }

            // `[NOT] IN (...)` / `[NOT] BETWEEN ... AND ...` / `[NOT] LIKE ...`
            if (self.at_keyword(Keyword::Not)
                || self.at_keyword(Keyword::In)
                || self.at_keyword(Keyword::Between)
                || self.at_keyword(Keyword::Like)
                || self.at_keyword(Keyword::Ilike)
                || self.at_keyword(Keyword::Regexp)
                || self.at_keyword(Keyword::Rlike))
                && 15 >= min_bp
            {
                let save = self.pos;
                let negated = self.eat_keyword(Keyword::Not);
                if self.eat_keyword(Keyword::In) {
                    self.expect(&TokenKind::LParen)?;
                    if matches!(
                        self.peek_kind(),
                        TokenKind::Keyword(Keyword::Select | Keyword::With)
                    ) {
                        let subquery = self.parse_query()?;
                        self.expect(&TokenKind::RParen)?;
                        lhs = Expr::InSubquery {
                            expr: Box::new(lhs),
                            subquery: Box::new(subquery),
                            negated,
                        };
                    } else {
                        let list = self.parse_comma_exprs_until_rparen()?;
                        lhs = Expr::InList {
                            expr: Box::new(lhs),
                            list,
                            negated,
                        };
                    }
                    continue;
                }
                if self.eat_keyword(Keyword::Between) {
                    let low = self.parse_expr_bp(16)?;
                    self.expect_keyword(Keyword::And)?;
                    let high = self.parse_expr_bp(16)?;
                    lhs = Expr::Between {
                        expr: Box::new(lhs),
                        low: Box::new(low),
                        high: Box::new(high),
                        negated,
                    };
                    continue;
                }
                if negated {
                    let neg_op = if self.eat_keyword(Keyword::Like) {
                        Some(BinaryOperator::NotLike)
                    } else if self.eat_keyword(Keyword::Ilike) {
                        Some(BinaryOperator::NotIlike)
                    } else if self.eat_keyword(Keyword::Regexp) || self.eat_keyword(Keyword::Rlike)
                    {
                        Some(BinaryOperator::NotRegexp)
                    } else {
                        None
                    };
                    if let Some(op) = neg_op {
                        let rhs = self.parse_expr_bp(16)?;
                        lhs = Expr::BinaryOp {
                            left: Box::new(lhs),
                            op,
                            right: Box::new(rhs),
                        };
                        continue;
                    }
                    self.pos = save;
                }
            }

            // Lambda `x -> expr`
            if matches!(self.peek_kind(), TokenKind::Arrow) && 3 >= min_bp {
                self.advance();
                let param = match lhs {
                    Expr::Ident(id) => id,
                    _ => {
                        let span = self.prev_span();
                        self.error(span, "expected parameter identifier before `->`");
                        return Err(());
                    }
                };
                let body = self.parse_expr_bp(3)?;
                lhs = Expr::Lambda {
                    params: vec![param],
                    body: Box::new(body),
                };
                continue;
            }

            let Some((op, l_bp, r_bp)) = self.peek_infix_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.advance();
            let rhs = self.parse_expr_bp(r_bp)?;
            lhs = Expr::BinaryOp {
                left: Box::new(lhs),
                op,
                right: Box::new(rhs),
            };
        }

        Ok(lhs)
    }

    fn peek_infix_op(&self) -> Option<(BinaryOperator, u8, u8)> {
        match self.peek_kind() {
            TokenKind::Keyword(Keyword::Or) => Some((BinaryOperator::Or, 5, 6)),
            TokenKind::Keyword(Keyword::And) | TokenKind::AndAnd => {
                Some((BinaryOperator::And, 7, 8))
            }
            TokenKind::Eq => Some((BinaryOperator::Eq, 15, 16)),
            TokenKind::NullSafeEq => Some((BinaryOperator::NullSafeEq, 15, 16)),
            TokenKind::Neq => Some((BinaryOperator::Neq, 15, 16)),
            TokenKind::Lt => Some((BinaryOperator::Lt, 15, 16)),
            TokenKind::Lte => Some((BinaryOperator::Lte, 15, 16)),
            TokenKind::Gt => Some((BinaryOperator::Gt, 15, 16)),
            TokenKind::Gte => Some((BinaryOperator::Gte, 15, 16)),
            TokenKind::Keyword(Keyword::Like) => Some((BinaryOperator::Like, 15, 16)),
            TokenKind::Keyword(Keyword::Ilike) => Some((BinaryOperator::Ilike, 15, 16)),
            TokenKind::Keyword(Keyword::Regexp | Keyword::Rlike) => {
                Some((BinaryOperator::Regexp, 15, 16))
            }
            TokenKind::Keyword(Keyword::MatchAny) => Some((BinaryOperator::MatchAny, 15, 16)),
            TokenKind::Keyword(Keyword::MatchAll) => Some((BinaryOperator::MatchAll, 15, 16)),
            TokenKind::Keyword(Keyword::MatchPhrase) => Some((BinaryOperator::MatchPhrase, 15, 16)),
            TokenKind::Keyword(Keyword::MatchPhrasePrefix) => {
                Some((BinaryOperator::MatchPhrasePrefix, 15, 16))
            }
            TokenKind::Keyword(Keyword::MatchRegexp) => Some((BinaryOperator::MatchRegexp, 15, 16)),
            TokenKind::Concat => Some((BinaryOperator::Concat, 18, 19)),
            TokenKind::Plus => Some((BinaryOperator::Plus, 20, 21)),
            TokenKind::Minus => Some((BinaryOperator::Minus, 20, 21)),
            TokenKind::Star => Some((BinaryOperator::Multiply, 25, 26)),
            TokenKind::Slash => Some((BinaryOperator::Divide, 25, 26)),
            TokenKind::Keyword(Keyword::Div) => Some((BinaryOperator::IntDivide, 25, 26)),
            TokenKind::Percent => Some((BinaryOperator::Modulo, 25, 26)),
            _ => None,
        }
    }

    fn parse_prefix(&mut self) -> Result<Expr, ()> {
        let span = self.current_span();
        match self.peek_kind().clone() {
            TokenKind::Plus => {
                self.advance();
                Ok(Expr::UnaryOp {
                    op: UnaryOperator::Plus,
                    expr: Box::new(self.parse_expr_bp(30)?),
                })
            }
            TokenKind::Minus => {
                self.advance();
                Ok(Expr::UnaryOp {
                    op: UnaryOperator::Minus,
                    expr: Box::new(self.parse_expr_bp(30)?),
                })
            }
            TokenKind::Keyword(Keyword::Not) => {
                self.advance();
                if self.eat_keyword(Keyword::Exists) {
                    self.expect(&TokenKind::LParen)?;
                    let subquery = self.parse_query()?;
                    self.expect(&TokenKind::RParen)?;
                    return Ok(Expr::Exists {
                        subquery: Box::new(subquery),
                        negated: true,
                    });
                }
                Ok(Expr::UnaryOp {
                    op: UnaryOperator::Not,
                    expr: Box::new(self.parse_expr_bp(10)?),
                })
            }
            TokenKind::Keyword(Keyword::Exists) => {
                self.advance();
                self.expect(&TokenKind::LParen)?;
                let subquery = self.parse_query()?;
                self.expect(&TokenKind::RParen)?;
                Ok(Expr::Exists {
                    subquery: Box::new(subquery),
                    negated: false,
                })
            }
            TokenKind::Number(n) => {
                self.advance();
                Ok(Expr::Number(n))
            }
            TokenKind::StringLit(s) => {
                self.advance();
                Ok(Expr::String(s))
            }
            TokenKind::Keyword(Keyword::True) => {
                self.advance();
                Ok(Expr::Bool(true))
            }
            TokenKind::Keyword(Keyword::False) => {
                self.advance();
                Ok(Expr::Bool(false))
            }
            TokenKind::Keyword(Keyword::Null) => {
                self.advance();
                Ok(Expr::Null)
            }
            TokenKind::Keyword(Keyword::Interval) => {
                self.advance();
                let value = self.parse_expr_bp(30)?;
                let unit = self.parse_attr_ident()?.value.to_ascii_uppercase();
                Ok(Expr::Interval {
                    value: Box::new(value),
                    unit,
                })
            }
            TokenKind::MacroIdent(name) => {
                self.advance();
                let id = Ident::new(name, false, span);
                if self.eat(&TokenKind::LParen) {
                    let args = self.parse_comma_exprs_until_rparen()?;
                    Ok(Expr::MacroCall { name: id, args })
                } else {
                    Ok(Expr::MacroVar(id))
                }
            }
            TokenKind::Keyword(Keyword::Case) => self.parse_case_expr(),
            TokenKind::Keyword(Keyword::Cast) => self.parse_cast_expr(false),
            TokenKind::Keyword(Keyword::TryCast) => self.parse_cast_expr(true),
            TokenKind::Ident(s)
                if s.eq_ignore_ascii_case("SAFE_CAST")
                    && matches!(self.peek_kind_at(1), Some(TokenKind::LParen)) =>
            {
                self.parse_cast_expr(true)
            }
            TokenKind::Keyword(Keyword::Extract) => self.parse_extract_expr(),
            TokenKind::Keyword(Keyword::Rollup) => {
                self.advance();
                let args = self.parse_expr_list_parens()?;
                Ok(Expr::Rollup(args))
            }
            TokenKind::Keyword(Keyword::Cube) => {
                self.advance();
                let args = self.parse_expr_list_parens()?;
                Ok(Expr::Cube(args))
            }
            TokenKind::Keyword(Keyword::Grouping) => self.parse_grouping_sets_expr(),
            TokenKind::LBracket => {
                self.advance();
                let mut elems = Vec::new();
                while !matches!(self.peek_kind(), TokenKind::RBracket | TokenKind::Eof) {
                    elems.push(self.parse_expr()?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(&TokenKind::RBracket)?;
                Ok(Expr::ArrayLit(elems))
            }
            TokenKind::LParen => {
                self.advance();
                if matches!(
                    self.peek_kind(),
                    TokenKind::Keyword(Keyword::Select | Keyword::With)
                ) {
                    let subquery = self.parse_query()?;
                    self.expect(&TokenKind::RParen)?;
                    return Ok(Expr::Subquery(Box::new(subquery)));
                }
                let mut exprs = self.parse_comma_exprs_until_rparen()?;
                if self.eat(&TokenKind::Arrow) {
                    let params = exprs
                        .into_iter()
                        .map(|e| match e {
                            Expr::Ident(id) => Ok(id),
                            _ => {
                                self.error(span, "expected identifier in lambda parameter list");
                                Err(())
                            }
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    let body = self.parse_expr_bp(3)?;
                    return Ok(Expr::Lambda {
                        params,
                        body: Box::new(body),
                    });
                }
                if exprs.len() == 1 {
                    Ok(exprs.pop().unwrap())
                } else {
                    Ok(Expr::ArrayLit(exprs))
                }
            }
            TokenKind::Star => {
                self.advance();
                Ok(Expr::Ident(Ident::new("*", false, span)))
            }
            TokenKind::Ident(_) | TokenKind::QuotedIdent { .. } => self.parse_ident_or_call(),
            TokenKind::Keyword(Keyword::If)
                if matches!(self.peek_kind_at(1), Some(TokenKind::LParen)) =>
            {
                self.parse_ident_or_call()
            }
            TokenKind::Keyword(k) if k.is_non_reserved_ident() => self.parse_ident_or_call(),
            other => {
                self.error(
                    span,
                    format!("unexpected token {} in expression", other.describe()),
                );
                Err(())
            }
        }
    }

    fn parse_ident_or_call(&mut self) -> Result<Expr, ()> {
        let mut parts = vec![self.parse_attr_ident()?];
        while self.eat(&TokenKind::Dot) {
            if self.eat(&TokenKind::Star) {
                parts.push(Ident::new("*", false, self.prev_span()));
                return Ok(Expr::CompoundIdent(parts));
            }
            parts.push(self.parse_attr_ident()?);
        }

        if self.eat(&TokenKind::LParen) {
            let distinct = self.eat_keyword(Keyword::Distinct);
            let args = if self.eat(&TokenKind::RParen) {
                Vec::new()
            } else {
                self.parse_comma_exprs_until_rparen()?
            };
            let filter = if self.is_ident_named("FILTER")
                && matches!(self.peek_kind_at(1), Some(TokenKind::LParen))
            {
                self.advance();
                self.expect(&TokenKind::LParen)?;
                self.expect_keyword(Keyword::Where)?;
                let pred = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                Some(Box::new(pred))
            } else {
                None
            };
            let over = if self.eat_keyword(Keyword::Over) {
                Some(self.parse_window_spec()?)
            } else {
                None
            };
            let span = parts
                .first()
                .unwrap()
                .span
                .merge(parts.last().unwrap().span);
            Ok(Expr::Function {
                name: TableRef { parts, span },
                distinct,
                args,
                filter,
                over,
            })
        } else if parts.len() == 1 {
            Ok(Expr::Ident(parts.pop().unwrap()))
        } else {
            Ok(Expr::CompoundIdent(parts))
        }
    }

    fn parse_window_spec(&mut self) -> Result<WindowSpec, ()> {
        self.expect(&TokenKind::LParen)?;
        let mut partition_by = Vec::new();
        if self.eat_keyword(Keyword::Partition) {
            self.expect_keyword(Keyword::By)?;
            loop {
                partition_by.push(self.parse_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let mut order_by = Vec::new();
        if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            loop {
                order_by.push(self.parse_order_by_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let frame = if self.at_keyword(Keyword::Rows) || self.at_keyword(Keyword::Range) {
            Some(self.consume_raw_until_rparen())
        } else {
            None
        };
        self.expect(&TokenKind::RParen)?;
        Ok(WindowSpec {
            partition_by,
            order_by,
            frame,
        })
    }

    fn parse_case_expr(&mut self) -> Result<Expr, ()> {
        self.expect_keyword(Keyword::Case)?;
        let operand = if !self.at_keyword(Keyword::When) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        let mut when_then = Vec::new();
        while self.eat_keyword(Keyword::When) {
            let cond = self.parse_expr()?;
            self.expect_keyword(Keyword::Then)?;
            let res = self.parse_expr()?;
            when_then.push((cond, res));
        }
        let else_expr = if self.eat_keyword(Keyword::Else) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_keyword(Keyword::End)?;
        Ok(Expr::Case {
            operand,
            when_then,
            else_expr,
        })
    }

    fn parse_cast_expr(&mut self, try_cast: bool) -> Result<Expr, ()> {
        self.advance();
        self.expect(&TokenKind::LParen)?;
        let expr = self.parse_expr()?;
        self.expect_keyword(Keyword::As)?;
        let data_type = self.consume_raw_until_rparen();
        self.expect(&TokenKind::RParen)?;
        Ok(Expr::Cast {
            expr: Box::new(expr),
            data_type,
            try_cast,
        })
    }

    fn consume_hints(&mut self) -> Vec<Hint> {
        let mut hints = Vec::new();
        while let TokenKind::Hint(raw) = self.peek_kind().clone() {
            self.advance();
            hints.extend(parse_hint_body(&raw));
        }
        hints
    }

    fn parse_table_ref(&mut self) -> Result<TableRef, ()> {
        if let TokenKind::MacroIdent(name) = self.peek_kind().clone() {
            let span = self.current_span();
            self.advance();
            return Ok(TableRef {
                parts: vec![Ident::new(format!("@{name}"), false, span)],
                span,
            });
        }
        let first = self.parse_attr_ident()?;
        let start = first.span;
        let mut parts = vec![first];
        while self.eat(&TokenKind::Dot) {
            parts.push(self.parse_attr_ident()?);
        }
        let end = parts.last().unwrap().span;
        Ok(TableRef {
            parts,
            span: start.merge(end),
        })
    }

    fn parse_ident(&mut self) -> Result<Ident, ()> {
        let span = self.current_span();
        match self.peek_kind().clone() {
            TokenKind::Ident(v) => {
                self.advance();
                Ok(Ident::new(v, false, span))
            }
            TokenKind::QuotedIdent { value, .. } => {
                self.advance();
                Ok(Ident::new(value, true, span))
            }
            other => {
                self.error(
                    span,
                    format!("expected identifier, found {}", other.describe()),
                );
                Err(())
            }
        }
    }

    fn eat_ident_ci(&mut self, expected: &str) -> bool {
        if matches!(self.peek_kind(), TokenKind::Ident(s) if s.eq_ignore_ascii_case(expected)) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_ident_ci(&mut self, expected: &str) -> Result<(), ()> {
        if self.eat_ident_ci(expected) {
            Ok(())
        } else {
            let span = self.current_span();
            self.error(
                span,
                format!(
                    "expected `{expected}`, found {}",
                    self.peek_kind().describe()
                ),
            );
            Err(())
        }
    }

    fn parse_branch_ref_ident(&mut self) -> Result<Ident, ()> {
        if let TokenKind::StringLit(v) = self.peek_kind().clone() {
            let span = self.current_span();
            self.advance();
            return Ok(Ident::new(v, false, span));
        }
        self.parse_attr_ident()
    }

    fn parse_attr_ident(&mut self) -> Result<Ident, ()> {
        let span = self.current_span();
        match self.peek_kind().clone() {
            TokenKind::Ident(v) => {
                self.advance();
                Ok(Ident::new(v, false, span))
            }
            TokenKind::QuotedIdent { value, .. } => {
                self.advance();
                Ok(Ident::new(value, true, span))
            }
            TokenKind::Keyword(k) => {
                self.advance();
                Ok(Ident::new(k.as_str().to_ascii_lowercase(), false, span))
            }
            other => {
                self.error(
                    span,
                    format!("expected identifier, found {}", other.describe()),
                );
                Err(())
            }
        }
    }

    fn parse_ident_list_parens(&mut self) -> Result<Vec<Ident>, ()> {
        self.expect(&TokenKind::LParen)?;
        let mut out = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            out.push(self.parse_attr_ident()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(out)
    }

    fn parse_expr_list_parens(&mut self) -> Result<Vec<Expr>, ()> {
        self.expect(&TokenKind::LParen)?;
        self.parse_comma_exprs_until_rparen()
    }

    fn parse_comma_exprs_until_rparen(&mut self) -> Result<Vec<Expr>, ()> {
        let mut out = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            out.push(self.parse_expr()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(out)
    }

    fn parse_kv_expr_parens(&mut self) -> Result<Vec<(Ident, Expr)>, ()> {
        self.expect(&TokenKind::LParen)?;
        let mut out = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            let k = self.parse_attr_ident()?;
            self.expect(&TokenKind::Eq)?;
            let v = self.parse_expr()?;
            out.push((k, v));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(out)
    }

    fn parse_properties_parens(&mut self) -> Result<Vec<(String, String)>, ()> {
        self.expect(&TokenKind::LParen)?;
        let mut props = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            let k = self.parse_string_or_ident()?;
            self.expect(&TokenKind::Eq)?;
            let v = self.parse_string_or_ident()?;
            props.push((k, v));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(props)
    }

    fn parse_string_or_ident(&mut self) -> Result<String, ()> {
        let span = self.current_span();
        match self.peek_kind().clone() {
            TokenKind::StringLit(s)
            | TokenKind::Ident(s)
            | TokenKind::Number(s)
            | TokenKind::QuotedIdent { value: s, .. } => {
                self.advance();
                Ok(s)
            }
            TokenKind::Keyword(k) => {
                self.advance();
                Ok(k.as_str().to_string())
            }
            other => {
                self.error(
                    span,
                    format!("expected string or identifier, found {}", other.describe()),
                );
                Err(())
            }
        }
    }

    fn parse_number_str(&mut self) -> Result<String, ()> {
        let span = self.current_span();
        match self.peek_kind().clone() {
            TokenKind::Number(n) => {
                self.advance();
                Ok(n)
            }
            other => {
                self.error(span, format!("expected number, found {}", other.describe()));
                Err(())
            }
        }
    }

    fn parse_duration_or_value_str(&mut self) -> Result<String, ()> {
        match self.peek_kind().clone() {
            TokenKind::Number(n) => {
                self.advance();
                if let TokenKind::Keyword(k) = self.peek_kind() {
                    if k.is_time_unit() {
                        let unit = k.as_str().to_string();
                        self.advance();
                        return Ok(format!("{n} {unit}"));
                    }
                }
                Ok(n)
            }
            TokenKind::StringLit(s) | TokenKind::Ident(s) => {
                self.advance();
                Ok(s)
            }
            other => {
                let span = self.current_span();
                self.error(
                    span,
                    format!("expected duration or value, found {}", other.describe()),
                );
                Err(())
            }
        }
    }

    fn consume_raw_until_comma_or_rparen(&mut self) -> String {
        let mut parts = Vec::new();
        let mut depth = 0usize;
        while !self.at_eof() {
            match self.peek_kind() {
                TokenKind::LParen => {
                    depth += 1;
                    parts.push("(".to_string());
                    self.advance();
                }
                TokenKind::RParen if depth == 0 => break,
                TokenKind::RParen => {
                    depth -= 1;
                    parts.push(")".to_string());
                    self.advance();
                }
                TokenKind::Comma if depth == 0 => break,
                _ => {
                    parts.push(self.token_raw_text());
                    self.advance();
                }
            }
        }
        format_type_tokens(&parts)
    }

    fn consume_raw_until_rparen(&mut self) -> String {
        let mut parts = Vec::new();
        let mut depth = 0usize;
        while !self.at_eof() {
            match self.peek_kind() {
                TokenKind::LParen => {
                    depth += 1;
                    parts.push("(".to_string());
                    self.advance();
                }
                TokenKind::RParen if depth == 0 => break,
                TokenKind::RParen => {
                    depth -= 1;
                    parts.push(")".to_string());
                    self.advance();
                }
                _ => {
                    parts.push(self.token_raw_text());
                    self.advance();
                }
            }
        }
        format_type_tokens(&parts)
    }

    fn consume_balanced_parens(&mut self) -> Vec<String> {
        let mut parts = Vec::new();
        let mut depth = 0usize;
        while !self.at_eof() {
            match self.peek_kind() {
                TokenKind::LParen => {
                    depth += 1;
                    parts.push("(".to_string());
                    self.advance();
                }
                TokenKind::RParen => {
                    parts.push(")".to_string());
                    self.advance();
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                _ => {
                    parts.push(self.token_raw_text());
                    self.advance();
                    if depth == 0 {
                        break;
                    }
                }
            }
        }
        parts
    }

    fn consume_balanced_clause(&mut self) -> String {
        let mut parts = Vec::new();
        let mut depth = 0usize;
        while !self.at_eof() {
            if depth == 0
                && (self.at_keyword(Keyword::Distributed)
                    || self.at_keyword(Keyword::Properties)
                    || self.at_keyword(Keyword::Index)
                    || self.at_keyword(Keyword::As)
                    || self.at_keyword(Keyword::Select)
                    || self.at_keyword(Keyword::With)
                    || matches!(self.peek_kind(), TokenKind::Semicolon))
            {
                break;
            }
            match self.peek_kind() {
                TokenKind::LParen => {
                    depth += 1;
                    parts.push("(".to_string());
                    self.advance();
                }
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    parts.push(")".to_string());
                    self.advance();
                }
                _ => {
                    parts.push(self.token_raw_text());
                    self.advance();
                }
            }
        }
        format_type_tokens(&parts)
    }

    fn token_raw_text(&self) -> String {
        match self.peek_kind() {
            TokenKind::Keyword(k) => k.as_str().to_string(),
            TokenKind::Ident(s) | TokenKind::Number(s) => s.clone(),
            TokenKind::QuotedIdent { value, quote } => format!("{quote}{value}{quote}"),
            TokenKind::StringLit(s) => format!("'{s}'"),
            TokenKind::MacroIdent(s) => format!("@{s}"),
            TokenKind::Comma => ",".to_string(),
            TokenKind::Dot => ".".to_string(),
            TokenKind::Colon => ":".to_string(),
            TokenKind::DoubleColon => "::".to_string(),
            TokenKind::Eq => "=".to_string(),
            TokenKind::Lt => "<".to_string(),
            TokenKind::Gt => ">".to_string(),
            TokenKind::LParen => "(".to_string(),
            TokenKind::RParen => ")".to_string(),
            TokenKind::LBracket => "[".to_string(),
            TokenKind::RBracket => "]".to_string(),
            other => other.describe(),
        }
    }

    fn parse_extract_expr(&mut self) -> Result<Expr, ()> {
        self.expect_keyword(Keyword::Extract)?;
        self.expect(&TokenKind::LParen)?;
        let field = self.parse_attr_ident()?.value.to_ascii_uppercase();
        self.expect_keyword(Keyword::From)?;
        let expr = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        Ok(Expr::Extract {
            field,
            expr: Box::new(expr),
        })
    }

    fn parse_grouping_sets_expr(&mut self) -> Result<Expr, ()> {
        self.expect_keyword(Keyword::Grouping)?;
        self.expect_keyword(Keyword::Sets)?;
        self.expect(&TokenKind::LParen)?;
        let mut sets = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            if self.eat(&TokenKind::LParen) {
                sets.push(self.parse_comma_exprs_until_rparen()?);
            } else {
                sets.push(vec![self.parse_expr()?]);
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(Expr::GroupingSets(sets))
    }

    fn parse_optional_branch(&mut self) -> Result<Option<Ident>, ()> {
        if let TokenKind::MacroIdent(b) = self.peek_kind().clone() {
            let span = self.current_span();
            self.advance();
            if b.eq_ignore_ascii_case("branch") && self.eat(&TokenKind::LParen) {
                let branch_name = self.parse_attr_ident()?;
                self.expect(&TokenKind::RParen)?;
                return Ok(Some(branch_name));
            }
            return Ok(Some(Ident::new(b, false, span)));
        }
        Ok(None)
    }

    fn recover_to_item_boundary(&mut self) {
        while !self.at_eof() {
            if self.eat(&TokenKind::Semicolon) {
                break;
            }
            if matches!(
                self.peek_kind(),
                TokenKind::Keyword(
                    Keyword::Model
                        | Keyword::Macro
                        | Keyword::Audit
                        | Keyword::Select
                        | Keyword::With
                        | Keyword::Create
                        | Keyword::Insert
                        | Keyword::Refresh
                        | Keyword::Alter
                )
            ) {
                break;
            }
            self.advance();
        }
    }

    fn peek_kind(&self) -> &TokenKind {
        self.tokens
            .get(self.pos)
            .map(|t| &t.kind)
            .unwrap_or(&TokenKind::Eof)
    }

    fn peek_kind_at(&self, offset: usize) -> Option<&TokenKind> {
        self.tokens.get(self.pos + offset).map(|t| &t.kind)
    }

    fn current_span(&self) -> Span {
        self.tokens
            .get(self.pos)
            .map(|t| t.span)
            .unwrap_or_default()
    }

    fn prev_span(&self) -> Span {
        if self.pos == 0 {
            self.current_span()
        } else {
            self.tokens
                .get(self.pos - 1)
                .map(|t| t.span)
                .unwrap_or_default()
        }
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Eof)
    }

    fn at(&self, kind: &TokenKind) -> bool {
        self.peek_kind() == kind
    }

    fn at_keyword(&self, kw: Keyword) -> bool {
        matches!(self.peek_kind(), TokenKind::Keyword(k) if *k == kw)
    }

    fn is_ident_named(&self, name: &str) -> bool {
        matches!(self.peek_kind(), TokenKind::Ident(s) if s.eq_ignore_ascii_case(name))
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.at(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn eat_keyword(&mut self, kw: Keyword) -> bool {
        if self.at_keyword(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: &TokenKind) -> Result<(), ()> {
        if self.eat(kind) {
            Ok(())
        } else {
            let span = self.current_span();
            let got = self.peek_kind().describe();
            self.error(span, format!("expected {}, found {got}", kind.describe()));
            Err(())
        }
    }

    fn expect_keyword(&mut self, kw: Keyword) -> Result<(), ()> {
        if self.eat_keyword(kw) {
            Ok(())
        } else {
            let span = self.current_span();
            let got = self.peek_kind().describe();
            self.error(span, format!("expected `{}`, found {got}", kw.as_str()));
            Err(())
        }
    }

    fn advance(&mut self) {
        if !self.at_eof() {
            self.pos += 1;
        }
    }

    fn error(&mut self, span: Span, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic::error(span, msg));
    }
}

fn parse_hint_body(raw: &str) -> Vec<Hint> {
    let lex = tokenize(raw);
    let mut parser = Parser {
        src: raw,
        tokens: lex.tokens,
        pos: 0,
        diagnostics: Vec::new(),
    };
    let mut hints = Vec::new();
    while !parser.at_eof() {
        let Ok(name) = parser.parse_attr_ident() else {
            break;
        };
        match name.value.to_ascii_uppercase().as_str() {
            "SET_VAR" if parser.at(&TokenKind::LParen) => {
                if let Ok(kvs) = parser.parse_kv_expr_parens() {
                    hints.push(Hint::SetVar(kvs));
                } else {
                    hints.push(Hint::Raw(raw.to_string()));
                    break;
                }
            }
            "LEADING" if parser.at(&TokenKind::LParen) => {
                if let Ok(ids) = parser.parse_ident_list_parens() {
                    hints.push(Hint::Leading(ids));
                } else {
                    hints.push(Hint::Raw(raw.to_string()));
                    break;
                }
            }
            "BROADCAST" => hints.push(Hint::Broadcast),
            "SHUFFLE" => hints.push(Hint::Shuffle),
            "USE_MV" if parser.at(&TokenKind::LParen) => {
                parser.advance();
                let mut tables = Vec::new();
                while !matches!(parser.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    if let Ok(tr) = parser.parse_table_ref() {
                        tables.push(tr);
                    } else {
                        break;
                    }
                    if !parser.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                let _ = parser.expect(&TokenKind::RParen);
                hints.push(Hint::UseMv(tables));
            }
            "NO_USE_MV" if parser.at(&TokenKind::LParen) => {
                parser.advance();
                let mut tables = Vec::new();
                while !matches!(parser.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
                    if let Ok(tr) = parser.parse_table_ref() {
                        tables.push(tr);
                    } else {
                        break;
                    }
                    if !parser.eat(&TokenKind::Comma) {
                        break;
                    }
                }
                let _ = parser.expect(&TokenKind::RParen);
                hints.push(Hint::NoUseMv(tables));
            }
            _ => {
                hints.push(Hint::Raw(raw.to_string()));
                break;
            }
        }
        let _ = parser.eat(&TokenKind::Comma);
    }
    if hints.is_empty() && !raw.trim().is_empty() {
        hints.push(Hint::Raw(raw.trim().to_string()));
    }
    hints
}

fn format_type_tokens(parts: &[String]) -> String {
    let mut out = String::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0
            && p != "("
            && p != ")"
            && p != "["
            && p != "]"
            && p != "<"
            && p != ">"
            && p != ","
            && p != "."
            && p != ":"
            && !parts[i - 1].ends_with('(')
            && !parts[i - 1].ends_with('[')
            && !parts[i - 1].ends_with('<')
            && !parts[i - 1].ends_with('.')
            && !parts[i - 1].ends_with(':')
        {
            out.push(' ');
        }
        out.push_str(p);
    }
    out
}
