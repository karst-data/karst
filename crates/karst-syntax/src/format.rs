//! Canonical SQL formatter (preserving hints and trivia) and normalizer (for AST hashing).

use std::fmt::Write;

use crate::ast::{
    AlterTableBranchStmt, AuditDef, BinaryOperator, BranchOp, CreateMvStmt, CreateTableStmt,
    CreateViewStmt, DorisBuckets, DorisDistribution, DorisIndex, DorisKeyModel, DorisKeyType,
    DorisStorageSpec, Expr, FileItem, Hint, HotTierSpec, HybridStorageSpec, HybridWriteMode,
    IcebergStorageSpec, Ident, InsertStmt, JoinConstraint, JoinKind, MacroDef, ModelDef,
    ModelHeader, ModelKind, OrderByExpr, Query, RefreshMvStmt, Select, SelectItem, SetExpr,
    SetOperator, Statement, StorageSpec, TableFactor, TableRef, TableWithJoins, TimeTravel,
    UnaryOperator, WindowSpec,
};
use crate::span::Span;
use crate::token::{Trivia, TriviaStore};

#[must_use]
pub fn format_file(items: &[FileItem], trivia: &TriviaStore) -> String {
    let all_trivia: Vec<&Trivia> = trivia.iter().flat_map(|(_, list)| list.iter()).collect();
    let mut trivia_idx = 0usize;
    let mut out = String::new();

    for (i, item) in items.iter().enumerate() {
        let item_span = item_span(item);
        while trivia_idx < all_trivia.len() && all_trivia[trivia_idx].span.end <= item_span.start {
            let _ = writeln!(out, "{}", all_trivia[trivia_idx].text);
            trivia_idx += 1;
        }
        // Skip interior trivia inside an item span during top-level formatting;
        // item-internal comments are preserved at top boundaries.
        while trivia_idx < all_trivia.len() && all_trivia[trivia_idx].span.end <= item_span.end {
            trivia_idx += 1;
        }

        if i > 0 && !out.ends_with("\n\n") && !out.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        format_item(item, false, &mut out);
        out.push(';');
        out.push('\n');
    }

    while trivia_idx < all_trivia.len() {
        let _ = writeln!(out, "{}", all_trivia[trivia_idx].text);
        trivia_idx += 1;
    }

    out
}

/// Deterministic canonical string stripping trivia comments and formatting noise for hashing.
#[must_use]
pub fn normalize_file(items: &[FileItem]) -> String {
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        format_item(item, true, &mut out);
        out.push(';');
    }
    out
}

const fn item_span(item: &FileItem) -> Span {
    match item {
        FileItem::Model(m) => m.span,
        FileItem::Macro(m) => m.span,
        FileItem::Audit(a) => a.span,
        FileItem::Statement(s) => match s {
            Statement::Query(q) => q.span,
            Statement::CreateTable(c) => c.span,
            Statement::CreateView(v) => v.span,
            Statement::CreateMaterializedView(mv) => mv.span,
            Statement::RefreshMaterializedView(r) => r.span,
            Statement::Insert(i) => i.span,
            Statement::AlterTableBranch(a) => a.span,
            Statement::AdminDdl { span, .. } => *span,
            Statement::Error(sp) => *sp,
        },
        FileItem::Error(sp) => *sp,
    }
}

fn format_item(item: &FileItem, normalize: bool, out: &mut String) {
    match item {
        FileItem::Model(m) => format_model(m, normalize, out),
        FileItem::Macro(m) => format_macro(m, normalize, out),
        FileItem::Audit(a) => format_audit(a, normalize, out),
        FileItem::Statement(s) => format_statement(s, normalize, out),
        FileItem::Error(_) => out.push_str("/* <syntax-error> */"),
    }
}

fn format_model(model: &ModelDef, normalize: bool, out: &mut String) {
    format_model_header(&model.header, normalize, out);
    if let Some(q) = &model.query {
        out.push_str(";\n\n");
        format_query(q, normalize, 0, out);
    }
}

fn format_model_header(h: &ModelHeader, normalize: bool, out: &mut String) {
    out.push_str("MODEL (\n  name ");
    format_table_ref(&h.name, normalize, out);
    out.push_str(",\n  kind ");
    format_model_kind(&h.kind, normalize, out);
    if let Some(storage) = &h.storage {
        out.push_str(",\n  storage ");
        format_storage_spec(storage, normalize, 2, out);
    }
    if !h.grain.is_empty() {
        out.push_str(",\n  grain (");
        format_ident_list(&h.grain, normalize, out);
        out.push(')');
    }
    if !h.audits.is_empty() {
        out.push_str(",\n  audits (");
        for (i, a) in h.audits.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_expr(a, normalize, out);
        }
        out.push(')');
    }
    if !h.session.is_empty() {
        out.push_str(",\n  session (");
        for (i, (k, v)) in h.session.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_ident(k, normalize, out);
            out.push_str(" = ");
            format_expr(v, normalize, out);
        }
        out.push(')');
    }
    for (k, v) in &h.raw_props {
        out.push_str(",\n  ");
        format_ident(k, normalize, out);
        out.push(' ');
        format_expr(v, normalize, out);
    }
    out.push_str("\n)");
}

fn format_model_kind(kind: &ModelKind, normalize: bool, out: &mut String) {
    match kind {
        ModelKind::View => out.push_str("VIEW"),
        ModelKind::Full => out.push_str("FULL"),
        ModelKind::Seed => out.push_str("SEED"),
        ModelKind::External => out.push_str("EXTERNAL"),
        ModelKind::IncrementalByTimeRange {
            time_column,
            batch_size,
            lookback,
        } => {
            out.push_str("INCREMENTAL_BY_TIME_RANGE (time_column ");
            format_ident(time_column, normalize, out);
            if let Some(bs) = batch_size {
                let _ = write!(out, ", batch_size {bs}");
            }
            if let Some(lb) = lookback {
                let _ = write!(out, ", lookback {lb}");
            }
            out.push(')');
        }
        ModelKind::IncrementalByUniqueKey { unique_key } => {
            out.push_str("INCREMENTAL_BY_UNIQUE_KEY (unique_key (");
            format_ident_list(unique_key, normalize, out);
            out.push_str("))");
        }
        ModelKind::MaterializedView {
            refresh,
            partition_by,
        } => {
            let _ = write!(out, "MATERIALIZED_VIEW (refresh {refresh}");
            if !partition_by.is_empty() {
                out.push_str(", partition_by (");
                for (i, e) in partition_by.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    format_expr(e, normalize, out);
                }
                out.push(')');
            }
            out.push(')');
        }
        ModelKind::ScdType2 {
            unique_key,
            updated_at,
        } => {
            out.push_str("SCD_TYPE_2 (unique_key (");
            format_ident_list(unique_key, normalize, out);
            out.push(')');
            if let Some(col) = updated_at {
                out.push_str(", updated_at ");
                format_ident(col, normalize, out);
            }
            out.push(')');
        }
    }
}

fn format_storage_spec(spec: &StorageSpec, normalize: bool, indent: usize, out: &mut String) {
    match spec {
        StorageSpec::Doris(d) => {
            out.push_str("DORIS (");
            format_doris_storage_body(d, normalize, indent, out);
            out.push(')');
        }
        StorageSpec::Iceberg(ice) => {
            out.push_str("ICEBERG (");
            format_iceberg_storage_body(ice, normalize, out);
            out.push(')');
        }
        StorageSpec::HybridTiered(hyb) => {
            format_hybrid_storage_spec(hyb, normalize, indent, out);
        }
    }
}

fn format_doris_storage_body(
    d: &DorisStorageSpec,
    normalize: bool,
    _indent: usize,
    out: &mut String,
) {
    let mut first = true;
    let sep = |first: &mut bool, out: &mut String| {
        if !*first {
            out.push_str(", ");
        }
        *first = false;
    };

    if let Some(km) = &d.key_model {
        sep(&mut first, out);
        format_doris_key_model(km, normalize, out);
    }
    if let Some(pb) = &d.partition_by {
        sep(&mut first, out);
        let _ = write!(out, "partition_by {pb}");
    }
    if let Some(dist) = &d.distributed_by {
        sep(&mut first, out);
        out.push_str("distributed_by ");
        format_doris_distribution(dist, normalize, out);
    }
    if !d.indexes.is_empty() {
        sep(&mut first, out);
        out.push_str("indexes (");
        for (i, idx) in d.indexes.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_doris_index(idx, normalize, out);
        }
        out.push(')');
    }
    if let Some(cw) = &d.colocate_with {
        sep(&mut first, out);
        let _ = write!(out, "colocate_with '{cw}'");
    }
    if !d.properties.is_empty() {
        sep(&mut first, out);
        format_properties(&d.properties, out);
    }
}

fn format_doris_key_model(km: &DorisKeyModel, normalize: bool, out: &mut String) {
    let kw = match km.key_type {
        DorisKeyType::Duplicate => "DUPLICATE",
        DorisKeyType::Unique => "UNIQUE",
        DorisKeyType::Aggregate => "AGGREGATE",
    };
    let _ = write!(out, "key {kw} (");
    format_ident_list(&km.columns, normalize, out);
    out.push(')');
}

fn format_doris_distribution(dist: &DorisDistribution, normalize: bool, out: &mut String) {
    match dist {
        DorisDistribution::Hash { columns, buckets } => {
            out.push_str("HASH(");
            format_ident_list(columns, normalize, out);
            out.push_str(") BUCKETS ");
            format_doris_buckets(buckets, out);
        }
        DorisDistribution::Random { buckets } => {
            out.push_str("RANDOM BUCKETS ");
            format_doris_buckets(buckets, out);
        }
    }
}

fn format_doris_buckets(b: &DorisBuckets, out: &mut String) {
    match b {
        DorisBuckets::Count(n) => {
            let _ = write!(out, "{n}");
        }
        DorisBuckets::Auto => out.push_str("AUTO"),
        DorisBuckets::Template(t) => out.push_str(t),
    }
}

fn format_doris_index(idx: &DorisIndex, normalize: bool, out: &mut String) {
    out.push_str("INDEX ");
    format_ident(&idx.name, normalize, out);
    out.push_str(" (");
    format_ident_list(&idx.columns, normalize, out);
    out.push(')');
    if let Some(u) = &idx.using {
        let _ = write!(out, " USING {u}");
    }
    if !idx.properties.is_empty() {
        out.push(' ');
        format_properties(&idx.properties, out);
    }
}

fn format_iceberg_storage_body(ice: &IcebergStorageSpec, normalize: bool, out: &mut String) {
    let mut first = true;
    let sep = |first: &mut bool, out: &mut String| {
        if !*first {
            out.push_str(", ");
        }
        *first = false;
    };

    if let Some(cat) = &ice.catalog {
        sep(&mut first, out);
        out.push_str("catalog ");
        format_ident(cat, normalize, out);
    }
    if !ice.partition_by.is_empty() {
        sep(&mut first, out);
        out.push_str("partition_by (");
        for (i, e) in ice.partition_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_expr(e, normalize, out);
        }
        out.push(')');
    }
    if !ice.sort_order.is_empty() {
        sep(&mut first, out);
        out.push_str("sort_order (");
        for (i, o) in ice.sort_order.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_order_by_expr(o, normalize, out);
        }
        out.push(')');
    }
    if !ice.properties.is_empty() {
        sep(&mut first, out);
        format_properties(&ice.properties, out);
    }
}

fn format_hybrid_storage_spec(
    h: &HybridStorageSpec,
    normalize: bool,
    indent: usize,
    out: &mut String,
) {
    out.push_str("HYBRID_TIERED (watermark_column ");
    format_ident(&h.watermark_column, normalize, out);
    let mode = match h.write_mode {
        HybridWriteMode::HotFirst => "HOT_FIRST",
        HybridWriteMode::ColdFirst => "COLD_FIRST",
        HybridWriteMode::DualWrite => "DUAL_WRITE",
    };
    let _ = write!(out, ", write_mode {mode}");
    if let Some(offload) = &h.offload_after {
        let _ = write!(out, ", offload_after {offload}");
    }
    if let Some(retain) = &h.retain_hot {
        let _ = write!(out, ", retain_hot {retain}");
    }
    out.push_str(", hot ");
    match &h.hot {
        HotTierSpec::Managed(d) => {
            out.push_str("DORIS (");
            format_doris_storage_body(d, normalize, indent + 2, out);
            out.push(')');
        }
        HotTierSpec::External { table } => {
            out.push_str("EXTERNAL (table = ");
            format_table_ref(table, normalize, out);
            out.push(')');
        }
    }
    out.push_str(", cold ICEBERG (");
    format_iceberg_storage_body(&h.cold, normalize, out);
    out.push_str("))");
}

fn format_properties(props: &[(String, String)], out: &mut String) {
    out.push_str("PROPERTIES (");
    for (i, (k, v)) in props.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "'{k}' = '{v}'");
    }
    out.push(')');
}

fn format_macro(m: &MacroDef, normalize: bool, out: &mut String) {
    out.push_str("MACRO ");
    format_ident(&m.name, normalize, out);
    out.push('(');
    format_ident_list(&m.params, normalize, out);
    out.push_str(") AS\n  ");
    format_expr(&m.body, normalize, out);
}

fn format_audit(a: &AuditDef, normalize: bool, out: &mut String) {
    out.push_str("AUDIT (name ");
    format_ident(&a.name, normalize, out);
    if !a.args.is_empty() {
        out.push_str(", args (");
        format_ident_list(&a.args, normalize, out);
        out.push(')');
    }
    out.push_str(");\n\n");
    format_query(&a.query, normalize, 0, out);
}

fn format_statement(stmt: &Statement, normalize: bool, out: &mut String) {
    match stmt {
        Statement::Query(q) => format_query(q, normalize, 0, out),
        Statement::CreateTable(ct) => format_create_table(ct, normalize, out),
        Statement::CreateView(cv) => format_create_view(cv, normalize, out),
        Statement::CreateMaterializedView(mv) => format_create_mv(mv, normalize, out),
        Statement::RefreshMaterializedView(rmv) => format_refresh_mv(rmv, normalize, out),
        Statement::Insert(ins) => format_insert(ins, normalize, out),
        Statement::AlterTableBranch(alt) => format_alter_branch(alt, normalize, out),
        Statement::AdminDdl { sql, .. } => out.push_str(sql),
        Statement::Error(_) => out.push_str("/* <statement-error> */"),
    }
}

fn format_create_view(cv: &CreateViewStmt, normalize: bool, out: &mut String) {
    out.push_str("CREATE ");
    if cv.or_replace {
        out.push_str("OR REPLACE ");
    }
    out.push_str("VIEW ");
    if cv.if_not_exists {
        out.push_str("IF NOT EXISTS ");
    }
    format_table_ref(&cv.name, normalize, out);
    if !cv.columns.is_empty() {
        out.push_str(" (");
        format_ident_list(&cv.columns, normalize, out);
        out.push(')');
    }
    out.push_str(" AS\n");
    format_query(&cv.query, normalize, 0, out);
}

fn format_create_mv(mv: &CreateMvStmt, normalize: bool, out: &mut String) {
    out.push_str("CREATE MATERIALIZED VIEW ");
    if mv.if_not_exists {
        out.push_str("IF NOT EXISTS ");
    }
    format_table_ref(&mv.name, normalize, out);
    if let Some(bm) = &mv.build_mode {
        let _ = write!(out, " BUILD {bm}");
    }
    if mv.refresh_policy.is_some() || mv.refresh_trigger.is_some() {
        out.push_str(" REFRESH");
        if let Some(p) = &mv.refresh_policy {
            let _ = write!(out, " {p}");
        }
        if let Some(t) = &mv.refresh_trigger {
            let _ = write!(out, " {t}");
        }
    }
    if let Some(pb) = &mv.partition_by {
        let _ = write!(out, " PARTITION BY {pb}");
    }
    if let Some(st) = &mv.storage {
        if let Some(km) = &st.key_model {
            out.push(' ');
            format_doris_key_model_ddl(km, normalize, out);
        }
        if let Some(dist) = &st.distributed_by {
            out.push_str(" DISTRIBUTED BY ");
            format_doris_distribution(dist, normalize, out);
        }
        for idx in &st.indexes {
            out.push(' ');
            format_doris_index(idx, normalize, out);
        }
        if !st.properties.is_empty() {
            out.push(' ');
            format_properties(&st.properties, out);
        }
    }
    out.push_str(" AS\n");
    format_query(&mv.query, normalize, 0, out);
}

fn format_refresh_mv(rmv: &RefreshMvStmt, normalize: bool, out: &mut String) {
    out.push_str("REFRESH MATERIALIZED VIEW ");
    format_table_ref(&rmv.name, normalize, out);
    if !rmv.partitions.is_empty() {
        out.push_str(" PARTITIONS (");
        format_ident_list(&rmv.partitions, normalize, out);
        out.push(')');
    } else if let Some(pol) = &rmv.policy {
        let _ = write!(out, " {pol}");
    }
}

fn format_insert(ins: &InsertStmt, normalize: bool, out: &mut String) {
    out.push_str(if ins.overwrite {
        "INSERT OVERWRITE TABLE "
    } else {
        "INSERT INTO "
    });
    format_table_ref(&ins.table, normalize, out);
    if let Some(branch) = &ins.branch {
        out.push_str(" @BRANCH(");
        format_ident(branch, normalize, out);
        out.push(')');
    }
    if !ins.partitions.is_empty() {
        out.push_str(" PARTITION (");
        format_ident_list(&ins.partitions, normalize, out);
        out.push(')');
    }
    if let Some(lbl) = &ins.label {
        out.push_str(" WITH LABEL ");
        format_ident(lbl, normalize, out);
    }
    if !ins.columns.is_empty() {
        out.push_str(" (");
        format_ident_list(&ins.columns, normalize, out);
        out.push(')');
    }
    out.push('\n');
    format_query(&ins.source, normalize, 0, out);
}

fn format_alter_branch(alt: &AlterTableBranchStmt, normalize: bool, out: &mut String) {
    out.push_str("ALTER TABLE ");
    format_table_ref(&alt.table, normalize, out);
    if alt.op == BranchOp::FastForward {
        let escaped_ref = alt.ref_name.value.replace('\'', "''");
        let target = alt
            .target_ref
            .as_ref()
            .map(|id| id.value.replace('\'', "''"))
            .unwrap_or_default();
        let _ = write!(out, " FAST FORWARD '{escaped_ref}' TO '{target}'");
        return;
    }
    let op_str = match alt.op {
        BranchOp::CreateBranch => "CREATE BRANCH",
        BranchOp::ReplaceBranch => "CREATE OR REPLACE BRANCH",
        BranchOp::DropBranch => "DROP BRANCH",
        BranchOp::CreateTag => "CREATE TAG",
        BranchOp::ReplaceTag => "CREATE OR REPLACE TAG",
        BranchOp::DropTag => "DROP TAG",
        BranchOp::FastForward => unreachable!(),
    };
    let _ = write!(out, " {op_str}");
    if alt.if_not_exists {
        out.push_str(" IF NOT EXISTS");
    }
    if alt.if_exists {
        out.push_str(" IF EXISTS");
    }
    out.push(' ');
    format_ident(&alt.ref_name, normalize, out);
}

fn format_doris_key_model_ddl(km: &DorisKeyModel, normalize: bool, out: &mut String) {
    let kw = match km.key_type {
        DorisKeyType::Duplicate => "DUPLICATE KEY",
        DorisKeyType::Unique => "UNIQUE KEY",
        DorisKeyType::Aggregate => "AGGREGATE KEY",
    };
    let _ = write!(out, "{kw} (");
    format_ident_list(&km.columns, normalize, out);
    out.push(')');
}

fn format_create_table(ct: &CreateTableStmt, normalize: bool, out: &mut String) {
    out.push_str("CREATE ");
    if ct.external {
        out.push_str("EXTERNAL ");
    }
    out.push_str("TABLE ");
    if ct.if_not_exists {
        out.push_str("IF NOT EXISTS ");
    }
    format_table_ref(&ct.name, normalize, out);
    if !ct.columns.is_empty() {
        out.push_str(" (\n");
        for (i, col) in ct.columns.iter().enumerate() {
            if i > 0 {
                out.push_str(",\n");
            }
            out.push_str("  ");
            format_ident(&col.name, normalize, out);
            let _ = write!(out, " {}", col.data_type);
            if let Some(agg) = &col.agg_type {
                let _ = write!(out, " {agg}");
            }
            if let Some(nullable) = col.nullable {
                out.push_str(if nullable { " NULL" } else { " NOT NULL" });
            }
            if let Some(def) = &col.default_expr {
                let _ = write!(out, " DEFAULT {def}");
            }
            if let Some(comment) = &col.comment {
                let _ = write!(out, " COMMENT '{comment}'");
            }
        }
        out.push_str("\n)");
    }
    if let Some(storage) = &ct.storage {
        out.push(' ');
        format_storage_spec(storage, normalize, 0, out);
    }
}

fn format_query(q: &Query, normalize: bool, indent: usize, out: &mut String) {
    if !q.with.is_empty() {
        out.push_str("WITH ");
        for (i, cte) in q.with.iter().enumerate() {
            if i > 0 {
                out.push_str(",\n");
            }
            format_ident(&cte.name, normalize, out);
            if !cte.columns.is_empty() {
                out.push_str(" (");
                format_ident_list(&cte.columns, normalize, out);
                out.push(')');
            }
            out.push_str(" AS (\n");
            format_query(&cte.query, normalize, indent + 2, out);
            out.push('\n');
            push_indent(indent, out);
            out.push(')');
        }
        out.push('\n');
        push_indent(indent, out);
    }
    format_set_expr(&q.body, normalize, indent, out);
    if !q.order_by.is_empty() {
        out.push('\n');
        push_indent(indent, out);
        out.push_str("ORDER BY ");
        for (i, o) in q.order_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_order_by_expr(o, normalize, out);
        }
    }
    if let Some(lim) = &q.limit {
        out.push('\n');
        push_indent(indent, out);
        out.push_str("LIMIT ");
        format_expr(lim, normalize, out);
    }
    if let Some(off) = &q.offset {
        out.push_str(" OFFSET ");
        format_expr(off, normalize, out);
    }
}

fn format_set_expr(body: &SetExpr, normalize: bool, indent: usize, out: &mut String) {
    match body {
        SetExpr::Select(s) => format_select(s, normalize, indent, out),
        SetExpr::SetOp {
            op,
            all,
            left,
            right,
        } => {
            format_set_expr(left, normalize, indent, out);
            out.push('\n');
            push_indent(indent, out);
            let kw = match op {
                SetOperator::Union => "UNION",
                SetOperator::Intersect => "INTERSECT",
                SetOperator::Except => "EXCEPT",
            };
            out.push_str(kw);
            if *all {
                out.push_str(" ALL");
            }
            out.push('\n');
            push_indent(indent, out);
            format_set_expr(right, normalize, indent, out);
        }
        SetExpr::Values(rows) => {
            out.push_str("VALUES ");
            for (i, row) in rows.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push('(');
                for (j, e) in row.iter().enumerate() {
                    if j > 0 {
                        out.push_str(", ");
                    }
                    format_expr(e, normalize, out);
                }
                out.push(')');
            }
        }
    }
}

fn format_select(s: &Select, normalize: bool, indent: usize, out: &mut String) {
    push_indent(indent, out);
    out.push_str("SELECT");
    if !s.hints.is_empty() {
        out.push(' ');
        format_hints(&s.hints, normalize, out);
    }
    if s.distinct {
        out.push_str(" DISTINCT");
    }
    for (i, item) in s.projection.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('\n');
        push_indent(indent + 2, out);
        match item {
            SelectItem::Wildcard => out.push('*'),
            SelectItem::QualifiedWildcard(t) => {
                format_table_ref(t, normalize, out);
                out.push_str(".*");
            }
            SelectItem::Expr { expr, alias } => {
                format_expr(expr, normalize, out);
                if let Some(al) = alias {
                    out.push_str(" AS ");
                    format_ident(al, normalize, out);
                }
            }
        }
    }
    if !s.from.is_empty() {
        out.push('\n');
        push_indent(indent, out);
        out.push_str("FROM ");
        for (i, t) in s.from.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_table_with_joins(t, normalize, indent, out);
        }
    }
    if let Some(w) = &s.where_clause {
        out.push('\n');
        push_indent(indent, out);
        out.push_str("WHERE ");
        format_expr(w, normalize, out);
    }
    if !s.group_by.is_empty() {
        out.push('\n');
        push_indent(indent, out);
        out.push_str("GROUP BY ");
        for (i, g) in s.group_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_expr(g, normalize, out);
        }
    }
    if let Some(h) = &s.having {
        out.push('\n');
        push_indent(indent, out);
        out.push_str("HAVING ");
        format_expr(h, normalize, out);
    }
    if let Some(q) = &s.qualify {
        out.push('\n');
        push_indent(indent, out);
        out.push_str("QUALIFY ");
        format_expr(q, normalize, out);
    }
}

fn format_table_with_joins(twj: &TableWithJoins, normalize: bool, indent: usize, out: &mut String) {
    format_table_factor(&twj.relation, normalize, indent, out);
    for lv in &twj.lateral_views {
        out.push('\n');
        push_indent(indent, out);
        out.push_str("LATERAL VIEW ");
        format_expr(&lv.function, normalize, out);
        if let Some(ta) = &lv.table_alias {
            out.push(' ');
            format_ident(ta, normalize, out);
        }
        if !lv.column_aliases.is_empty() {
            out.push_str(" AS ");
            format_ident_list(&lv.column_aliases, normalize, out);
        }
    }
    for j in &twj.joins {
        out.push('\n');
        push_indent(indent, out);
        let kw = match j.kind {
            JoinKind::Inner => "INNER JOIN",
            JoinKind::Left => "LEFT JOIN",
            JoinKind::Right => "RIGHT JOIN",
            JoinKind::Full => "FULL JOIN",
            JoinKind::Cross => "CROSS JOIN",
            JoinKind::LeftSemi => "LEFT SEMI JOIN",
            JoinKind::LeftAnti => "LEFT ANTI JOIN",
            JoinKind::RightSemi => "RIGHT SEMI JOIN",
            JoinKind::RightAnti => "RIGHT ANTI JOIN",
            JoinKind::AsofInner => "ASOF INNER JOIN",
            JoinKind::AsofLeft => "ASOF LEFT JOIN",
        };
        out.push_str(kw);
        if !j.hints.is_empty() {
            out.push(' ');
            format_hints(&j.hints, normalize, out);
        }
        out.push(' ');
        format_table_factor(&j.relation, normalize, indent, out);
        match &j.constraint {
            Some(JoinConstraint::On(e)) => {
                out.push_str(" ON ");
                format_expr(e, normalize, out);
            }
            Some(JoinConstraint::Using(cols)) => {
                out.push_str(" USING (");
                format_ident_list(cols, normalize, out);
                out.push(')');
            }
            None => {}
        }
    }
}

fn format_table_factor(tf: &TableFactor, normalize: bool, indent: usize, out: &mut String) {
    match tf {
        TableFactor::Table {
            name,
            branch,
            time_travel,
            alias,
        } => {
            format_table_ref(name, normalize, out);
            if let Some(b) = branch {
                out.push_str("@BRANCH(");
                format_ident(b, normalize, out);
                out.push(')');
            }
            if let Some(tt) = time_travel {
                match tt.as_ref() {
                    TimeTravel::Version(e) => {
                        out.push_str(" FOR VERSION AS OF ");
                        format_expr(e, normalize, out);
                    }
                    TimeTravel::Timestamp(e) => {
                        out.push_str(" FOR TIME AS OF ");
                        format_expr(e, normalize, out);
                    }
                }
            }
            if let Some(al) = alias {
                out.push_str(" AS ");
                format_ident(al, normalize, out);
            }
        }
        TableFactor::Derived { subquery, alias } => {
            out.push_str("(\n");
            format_query(subquery, normalize, indent + 2, out);
            out.push('\n');
            push_indent(indent, out);
            out.push(')');
            if let Some(al) = alias {
                out.push_str(" AS ");
                format_ident(al, normalize, out);
            }
        }
    }
}

fn format_hints(hints: &[Hint], normalize: bool, out: &mut String) {
    out.push_str("/*+ ");
    for (i, h) in hints.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        match h {
            Hint::SetVar(kvs) => {
                out.push_str("SET_VAR(");
                for (j, (k, v)) in kvs.iter().enumerate() {
                    if j > 0 {
                        out.push_str(", ");
                    }
                    format_ident(k, normalize, out);
                    out.push_str(" = ");
                    format_expr(v, normalize, out);
                }
                out.push(')');
            }
            Hint::Leading(ids) => {
                out.push_str("LEADING(");
                format_ident_list(ids, normalize, out);
                out.push(')');
            }
            Hint::Broadcast => out.push_str("BROADCAST"),
            Hint::Shuffle => out.push_str("SHUFFLE"),
            Hint::UseMv(tables) => {
                out.push_str("USE_MV(");
                for (j, t) in tables.iter().enumerate() {
                    if j > 0 {
                        out.push_str(", ");
                    }
                    format_table_ref(t, normalize, out);
                }
                out.push(')');
            }
            Hint::NoUseMv(tables) => {
                out.push_str("NO_USE_MV(");
                for (j, t) in tables.iter().enumerate() {
                    if j > 0 {
                        out.push_str(", ");
                    }
                    format_table_ref(t, normalize, out);
                }
                out.push(')');
            }
            Hint::Raw(raw) => out.push_str(raw),
        }
    }
    out.push_str(" */");
}

fn format_order_by_expr(o: &OrderByExpr, normalize: bool, out: &mut String) {
    format_expr(&o.expr, normalize, out);
    if let Some(asc) = o.asc {
        out.push_str(if asc { " ASC" } else { " DESC" });
    }
    if let Some(nf) = o.nulls_first {
        out.push_str(if nf { " NULLS FIRST" } else { " NULLS LAST" });
    }
}

fn format_expr(expr: &Expr, normalize: bool, out: &mut String) {
    match expr {
        Expr::Ident(id) => format_ident(id, normalize, out),
        Expr::CompoundIdent(parts) => {
            for (i, p) in parts.iter().enumerate() {
                if i > 0 {
                    out.push('.');
                }
                format_ident(p, normalize, out);
            }
        }
        Expr::Number(n) => out.push_str(n),
        Expr::String(s) => {
            out.push('\'');
            out.push_str(&s.replace('\'', "''"));
            out.push('\'');
        }
        Expr::Bool(b) => out.push_str(if *b { "TRUE" } else { "FALSE" }),
        Expr::Null => out.push_str("NULL"),
        Expr::Interval { value, unit } => {
            out.push_str("INTERVAL ");
            format_expr_child(value, 30, normalize, out);
            let _ = write!(out, " {unit}");
        }
        Expr::MacroVar(id) => {
            out.push('@');
            format_ident(id, normalize, out);
        }
        Expr::MacroCall { name, args } => {
            out.push('@');
            format_ident(name, normalize, out);
            out.push('(');
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_expr(a, normalize, out);
            }
            out.push(')');
        }
        Expr::UnaryOp { op, expr } => {
            let sym = match op {
                UnaryOperator::Plus => "+",
                UnaryOperator::Minus => "-",
                UnaryOperator::Not => "NOT ",
            };
            out.push_str(sym);
            match op {
                UnaryOperator::Not => format_expr_child(expr, 10, normalize, out),
                UnaryOperator::Plus | UnaryOperator::Minus => {
                    if matches!(
                        expr.as_ref(),
                        Expr::UnaryOp {
                            op: UnaryOperator::Plus | UnaryOperator::Minus,
                            ..
                        }
                    ) {
                        out.push('(');
                        format_expr(expr, normalize, out);
                        out.push(')');
                    } else {
                        format_expr_child(expr, 30, normalize, out);
                    }
                }
            }
        }
        Expr::BinaryOp { left, op, right } => {
            let (l_bp, r_bp) = binary_op_bp(*op);
            format_expr_child(left, l_bp, normalize, out);
            let sym = match op {
                BinaryOperator::Plus => " + ",
                BinaryOperator::Minus => " - ",
                BinaryOperator::Multiply => " * ",
                BinaryOperator::Divide => " / ",
                BinaryOperator::IntDivide => " DIV ",
                BinaryOperator::Modulo => " % ",
                BinaryOperator::Concat => " || ",
                BinaryOperator::Eq => " = ",
                BinaryOperator::NullSafeEq => " <=> ",
                BinaryOperator::Neq => " != ",
                BinaryOperator::Lt => " < ",
                BinaryOperator::Lte => " <= ",
                BinaryOperator::Gt => " > ",
                BinaryOperator::Gte => " >= ",
                BinaryOperator::And => " AND ",
                BinaryOperator::Or => " OR ",
                BinaryOperator::Like => " LIKE ",
                BinaryOperator::NotLike => " NOT LIKE ",
                BinaryOperator::Ilike => " ILIKE ",
                BinaryOperator::NotIlike => " NOT ILIKE ",
                BinaryOperator::Regexp => " REGEXP ",
                BinaryOperator::NotRegexp => " NOT REGEXP ",
                BinaryOperator::MatchAny => " MATCH_ANY ",
                BinaryOperator::MatchAll => " MATCH_ALL ",
                BinaryOperator::MatchPhrase => " MATCH_PHRASE ",
                BinaryOperator::MatchPhrasePrefix => " MATCH_PHRASE_PREFIX ",
                BinaryOperator::MatchRegexp => " MATCH_REGEXP ",
            };
            out.push_str(sym);
            format_expr_child(right, r_bp, normalize, out);
        }
        Expr::IsNull { expr, negated } => {
            format_expr_child(expr, 16, normalize, out);
            out.push_str(if *negated { " IS NOT NULL" } else { " IS NULL" });
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            format_expr_child(expr, 16, normalize, out);
            out.push_str(if *negated { " NOT IN (" } else { " IN (" });
            for (i, e) in list.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_expr(e, normalize, out);
            }
            out.push(')');
        }
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => {
            format_expr_child(expr, 16, normalize, out);
            out.push_str(if *negated { " NOT IN (" } else { " IN (" });
            format_query(subquery, normalize, 0, out);
            out.push(')');
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            format_expr_child(expr, 16, normalize, out);
            out.push_str(if *negated {
                " NOT BETWEEN "
            } else {
                " BETWEEN "
            });
            format_expr_child(low, 16, normalize, out);
            out.push_str(" AND ");
            format_expr_child(high, 16, normalize, out);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            out.push_str("CASE");
            if let Some(op) = operand {
                out.push(' ');
                format_expr(op, normalize, out);
            }
            for (w, t) in when_then {
                out.push_str(" WHEN ");
                format_expr(w, normalize, out);
                out.push_str(" THEN ");
                format_expr(t, normalize, out);
            }
            if let Some(el) = else_expr {
                out.push_str(" ELSE ");
                format_expr(el, normalize, out);
            }
            out.push_str(" END");
        }
        Expr::Cast {
            expr,
            data_type,
            try_cast,
        } => {
            out.push_str(if *try_cast { "TRY_CAST(" } else { "CAST(" });
            format_expr(expr, normalize, out);
            let _ = write!(out, " AS {data_type})");
        }
        Expr::Function {
            name,
            distinct,
            args,
            filter,
            over,
        } => {
            format_table_ref(name, normalize, out);
            out.push('(');
            if *distinct {
                out.push_str("DISTINCT ");
            }
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_expr(a, normalize, out);
            }
            out.push(')');
            if let Some(pred) = filter {
                out.push_str(" FILTER (WHERE ");
                format_expr(pred, normalize, out);
                out.push(')');
            }
            if let Some(w) = over {
                out.push_str(" OVER ");
                format_window_spec(w, normalize, out);
            }
        }
        Expr::Lambda { params, body } => {
            if params.len() == 1 {
                format_ident(&params[0], normalize, out);
            } else {
                out.push('(');
                format_ident_list(params, normalize, out);
                out.push(')');
            }
            out.push_str(" -> ");
            format_expr(body, normalize, out);
        }
        Expr::Subscript { expr, index } => {
            format_expr_child(expr, 35, normalize, out);
            out.push('[');
            format_expr(index, normalize, out);
            out.push(']');
        }
        Expr::ArrayLit(elems) => {
            out.push('[');
            for (i, e) in elems.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_expr(e, normalize, out);
            }
            out.push(']');
        }
        Expr::Subquery(q) => {
            out.push('(');
            format_query(q, normalize, 0, out);
            out.push(')');
        }
        Expr::Exists { subquery, negated } => {
            if *negated {
                out.push_str("NOT ");
            }
            out.push_str("EXISTS (");
            format_query(subquery, normalize, 0, out);
            out.push(')');
        }
        Expr::Extract { field, expr } => {
            let _ = write!(out, "EXTRACT({field} FROM ");
            format_expr(expr, normalize, out);
            out.push(')');
        }
        Expr::Rollup(exprs) => {
            out.push_str("ROLLUP(");
            for (i, e) in exprs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_expr(e, normalize, out);
            }
            out.push(')');
        }
        Expr::Cube(exprs) => {
            out.push_str("CUBE(");
            for (i, e) in exprs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                format_expr(e, normalize, out);
            }
            out.push(')');
        }
        Expr::GroupingSets(sets) => {
            out.push_str("GROUPING SETS (");
            for (i, set) in sets.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push('(');
                for (j, e) in set.iter().enumerate() {
                    if j > 0 {
                        out.push_str(", ");
                    }
                    format_expr(e, normalize, out);
                }
                out.push(')');
            }
            out.push(')');
        }
        Expr::Error(_) => out.push_str("/* <expr-error> */"),
    }
}

fn binary_op_bp(op: BinaryOperator) -> (u8, u8) {
    match op {
        BinaryOperator::Or => (5, 6),
        BinaryOperator::And => (7, 8),
        BinaryOperator::Eq
        | BinaryOperator::NullSafeEq
        | BinaryOperator::Neq
        | BinaryOperator::Lt
        | BinaryOperator::Lte
        | BinaryOperator::Gt
        | BinaryOperator::Gte
        | BinaryOperator::Like
        | BinaryOperator::NotLike
        | BinaryOperator::Ilike
        | BinaryOperator::NotIlike
        | BinaryOperator::Regexp
        | BinaryOperator::NotRegexp
        | BinaryOperator::MatchAny
        | BinaryOperator::MatchAll
        | BinaryOperator::MatchPhrase
        | BinaryOperator::MatchPhrasePrefix
        | BinaryOperator::MatchRegexp => (16, 16),
        BinaryOperator::Concat => (18, 19),
        BinaryOperator::Plus | BinaryOperator::Minus => (20, 21),
        BinaryOperator::Multiply
        | BinaryOperator::Divide
        | BinaryOperator::IntDivide
        | BinaryOperator::Modulo => (25, 26),
    }
}

fn expr_prec(expr: &Expr) -> u8 {
    match expr {
        Expr::Lambda { .. } => 3,
        Expr::BinaryOp { op, .. } => match op {
            BinaryOperator::Or => 5,
            BinaryOperator::And => 7,
            BinaryOperator::Eq
            | BinaryOperator::NullSafeEq
            | BinaryOperator::Neq
            | BinaryOperator::Lt
            | BinaryOperator::Lte
            | BinaryOperator::Gt
            | BinaryOperator::Gte
            | BinaryOperator::Like
            | BinaryOperator::NotLike
            | BinaryOperator::Ilike
            | BinaryOperator::NotIlike
            | BinaryOperator::Regexp
            | BinaryOperator::NotRegexp
            | BinaryOperator::MatchAny
            | BinaryOperator::MatchAll
            | BinaryOperator::MatchPhrase
            | BinaryOperator::MatchPhrasePrefix
            | BinaryOperator::MatchRegexp => 15,
            BinaryOperator::Concat => 18,
            BinaryOperator::Plus | BinaryOperator::Minus => 20,
            BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::IntDivide
            | BinaryOperator::Modulo => 25,
        },
        Expr::UnaryOp { op, .. } => match op {
            UnaryOperator::Not => 10,
            UnaryOperator::Plus | UnaryOperator::Minus => 30,
        },
        Expr::IsNull { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::Between { .. } => 15,
        Expr::Subscript { .. } => 35,
        _ => 100,
    }
}

fn format_expr_child(expr: &Expr, min_bp: u8, normalize: bool, out: &mut String) {
    if expr_prec(expr) < min_bp {
        out.push('(');
        format_expr(expr, normalize, out);
        out.push(')');
    } else {
        format_expr(expr, normalize, out);
    }
}

fn format_window_spec(w: &WindowSpec, normalize: bool, out: &mut String) {
    out.push('(');
    let mut need_space = false;
    if !w.partition_by.is_empty() {
        out.push_str("PARTITION BY ");
        for (i, e) in w.partition_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_expr(e, normalize, out);
        }
        need_space = true;
    }
    if !w.order_by.is_empty() {
        if need_space {
            out.push(' ');
        }
        out.push_str("ORDER BY ");
        for (i, o) in w.order_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            format_order_by_expr(o, normalize, out);
        }
        need_space = true;
    }
    if let Some(frame) = &w.frame {
        if need_space {
            out.push(' ');
        }
        out.push_str(frame);
    }
    out.push(')');
}

fn format_table_ref(t: &TableRef, normalize: bool, out: &mut String) {
    for (i, part) in t.parts.iter().enumerate() {
        if i > 0 {
            out.push('.');
        }
        format_ident(part, normalize, out);
    }
}

fn format_ident_list(ids: &[Ident], normalize: bool, out: &mut String) {
    for (i, id) in ids.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        format_ident(id, normalize, out);
    }
}

fn format_ident(id: &Ident, normalize: bool, out: &mut String) {
    if id.quoted {
        out.push('`');
        out.push_str(&id.value);
        out.push('`');
    } else if normalize {
        out.push_str(&id.value.to_ascii_lowercase());
    } else {
        out.push_str(&id.value);
    }
}

fn push_indent(indent: usize, out: &mut String) {
    for _ in 0..indent {
        out.push(' ');
    }
}
