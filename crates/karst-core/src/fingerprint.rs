//! Pure-Rust FIPS 180-4 SHA-256 and 3-way snapshot fingerprinting (`data` / `physical` / `meta`).

use std::collections::BTreeMap;
use std::fmt::Write;

use karst_semantics::{classify_hint, CanonicalTableRef, HintClass};
use karst_syntax::ast::{
    Cte, Expr, FileItem, Hint, ModelDef, ModelHeader, Query, Select, SelectItem, SetExpr,
    Statement, TableFactor, TableWithJoins, TimeTravel,
};
use karst_syntax::normalize_file;

use crate::loader::LoadedModel;
use crate::macros::MacroRegistry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFingerprints {
    pub snapshot_id: String,
    pub data_hash: String,
    pub physical_hash: String,
    pub meta_hash: String,
}

/// Pure-Rust FIPS 180-4 SHA-256 digest returned as lowercase 64-char hex.
#[must_use]
pub fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let (chunks, _) = msg.as_chunks::<64>();
    for chunk in chunks {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

/// Remove `HintClass::ExecutionOnly` hints recursively so execution tuning does not alter `data_hash`.
#[must_use]
pub fn strip_execution_only_hints(query: &Query) -> Query {
    strip_query(query, false)
}

fn strip_query(query: &Query, keep_exec_only_only: bool) -> Query {
    Query {
        with: query
            .with
            .iter()
            .map(|c| Cte {
                name: c.name.clone(),
                columns: c.columns.clone(),
                query: strip_query(&c.query, keep_exec_only_only),
            })
            .collect(),
        body: strip_set_expr(&query.body, keep_exec_only_only),
        order_by: query.order_by.clone(),
        limit: query.limit.clone(),
        offset: query.offset.clone(),
        span: query.span,
    }
}

fn strip_set_expr(body: &SetExpr, keep_exec_only_only: bool) -> SetExpr {
    match body {
        SetExpr::Select(s) => SetExpr::Select(Box::new(strip_select(s, keep_exec_only_only))),
        SetExpr::SetOp {
            op,
            all,
            left,
            right,
        } => SetExpr::SetOp {
            op: *op,
            all: *all,
            left: Box::new(strip_set_expr(left, keep_exec_only_only)),
            right: Box::new(strip_set_expr(right, keep_exec_only_only)),
        },
        SetExpr::Values(rows) => SetExpr::Values(rows.clone()),
    }
}

fn strip_select(s: &Select, keep_exec_only_only: bool) -> Select {
    let filter_hint = |h: &Hint| {
        if keep_exec_only_only {
            classify_hint(h) == HintClass::ExecutionOnly
        } else {
            classify_hint(h) == HintClass::Semantic
        }
    };

    Select {
        hints: s.hints.iter().filter(|h| filter_hint(h)).cloned().collect(),
        distinct: s.distinct,
        projection: s
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::Expr { expr, alias } => SelectItem::Expr {
                    expr: strip_expr(expr, keep_exec_only_only),
                    alias: alias.clone(),
                },
                other => other.clone(),
            })
            .collect(),
        from: s
            .from
            .iter()
            .map(|twj| strip_twj(twj, keep_exec_only_only))
            .collect(),
        where_clause: s
            .where_clause
            .as_ref()
            .map(|e| strip_expr(e, keep_exec_only_only)),
        group_by: s
            .group_by
            .iter()
            .map(|e| strip_expr(e, keep_exec_only_only))
            .collect(),
        having: s
            .having
            .as_ref()
            .map(|e| strip_expr(e, keep_exec_only_only)),
        qualify: s
            .qualify
            .as_ref()
            .map(|e| strip_expr(e, keep_exec_only_only)),
    }
}

fn strip_twj(twj: &TableWithJoins, keep_exec_only_only: bool) -> TableWithJoins {
    let filter_hint = |h: &Hint| {
        if keep_exec_only_only {
            classify_hint(h) == HintClass::ExecutionOnly
        } else {
            classify_hint(h) == HintClass::Semantic
        }
    };
    TableWithJoins {
        relation: strip_table_factor(&twj.relation, keep_exec_only_only),
        lateral_views: twj.lateral_views.clone(),
        joins: twj
            .joins
            .iter()
            .map(|j| karst_syntax::ast::Join {
                hints: j.hints.iter().filter(|h| filter_hint(h)).cloned().collect(),
                kind: j.kind,
                relation: strip_table_factor(&j.relation, keep_exec_only_only),
                constraint: j.constraint.clone(),
            })
            .collect(),
    }
}

fn strip_table_factor(tf: &TableFactor, keep_exec_only_only: bool) -> TableFactor {
    match tf {
        TableFactor::Table {
            name,
            branch,
            time_travel,
            alias,
        } => TableFactor::Table {
            name: name.clone(),
            branch: branch.clone(),
            time_travel: time_travel.as_ref().map(|tt| {
                Box::new(match tt.as_ref() {
                    TimeTravel::Version(e) => TimeTravel::Version(e.clone()),
                    TimeTravel::Timestamp(e) => TimeTravel::Timestamp(e.clone()),
                })
            }),
            alias: alias.clone(),
        },
        TableFactor::Derived { subquery, alias } => TableFactor::Derived {
            subquery: Box::new(strip_query(subquery, keep_exec_only_only)),
            alias: alias.clone(),
        },
    }
}

fn strip_expr(expr: &Expr, keep_exec_only_only: bool) -> Expr {
    match expr {
        Expr::Subquery(q) => Expr::Subquery(Box::new(strip_query(q, keep_exec_only_only))),
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(strip_expr(expr, keep_exec_only_only)),
            subquery: Box::new(strip_query(subquery, keep_exec_only_only)),
            negated: *negated,
        },
        Expr::Exists { subquery, negated } => Expr::Exists {
            subquery: Box::new(strip_query(subquery, keep_exec_only_only)),
            negated: *negated,
        },
        Expr::UnaryOp { op, expr } => Expr::UnaryOp {
            op: *op,
            expr: Box::new(strip_expr(expr, keep_exec_only_only)),
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(strip_expr(left, keep_exec_only_only)),
            op: *op,
            right: Box::new(strip_expr(right, keep_exec_only_only)),
        },
        _ => expr.clone(),
    }
}

/// Compute content-addressed 3-way fingerprints (`data`, `physical`, `meta`, `snapshot_id`).
#[must_use]
pub fn compute_fingerprints(
    model: &LoadedModel,
    expanded_query: Option<&Query>,
    used_macros: &[String],
    macros: &MacroRegistry,
    upstream_data_hashes: &BTreeMap<CanonicalTableRef, String>,
) -> ModelFingerprints {
    compute_fingerprints_with_plugins(
        model,
        expanded_query,
        used_macros,
        macros,
        upstream_data_hashes,
        &BTreeMap::new(),
    )
}

/// Compute content-addressed 3-way fingerprints including Tier-2 WASM plugin SHA-256 digests.
#[must_use]
pub fn compute_fingerprints_with_plugins(
    model: &LoadedModel,
    expanded_query: Option<&Query>,
    used_macros: &[String],
    macros: &MacroRegistry,
    upstream_data_hashes: &BTreeMap<CanonicalTableRef, String>,
    plugin_hashes: &BTreeMap<String, String>,
) -> ModelFingerprints {
    // 1. data_hash: canonical name + normalized query (semantic hints only) + upstream data_hashes + used macros
    let mut data_buf = String::new();
    let _ = writeln!(data_buf, "model:{}", model.canonical_name.display_fqn());
    if let Some(q) = expanded_query {
        let stripped = strip_execution_only_hints(q);
        let norm = normalize_file(&[FileItem::Statement(Statement::Query(Box::new(stripped)))]);
        let _ = writeln!(data_buf, "query:{norm}");
    }
    for (up_name, up_hash) in upstream_data_hashes {
        let _ = writeln!(data_buf, "upstream:{}={up_hash}", up_name.display_fqn());
    }
    for macro_name in used_macros {
        if let Some(def) = macros.get(macro_name) {
            let norm = normalize_file(&[FileItem::Macro(Box::new(def.clone()))]);
            let _ = writeln!(data_buf, "macro:{norm}");
        }
    }
    for (macro_name, plugin_sha) in plugin_hashes {
        let _ = writeln!(data_buf, "wasm_macro:{macro_name}={plugin_sha}");
    }
    let data_hash = sha256_hex(data_buf.as_bytes());

    // 2. physical_hash: model kind + normalized storage spec
    let phys_model = ModelDef {
        header: ModelHeader {
            name: model.def.header.name.clone(),
            kind: model.def.header.kind.clone(),
            storage: model.def.header.storage.clone(),
            grain: Vec::new(),
            audits: Vec::new(),
            session: Vec::new(),
            raw_props: Vec::new(),
            span: model.def.header.span,
        },
        query: None,
        span: model.def.span,
    };
    let phys_norm = normalize_file(&[FileItem::Model(Box::new(phys_model))]);
    let physical_hash = sha256_hex(phys_norm.as_bytes());

    // 3. meta_hash: grain, audits, session, raw_props, and ExecutionOnly hints
    let meta_model = ModelDef {
        header: ModelHeader {
            name: model.def.header.name.clone(),
            kind: model.def.header.kind.clone(),
            storage: None,
            grain: model.def.header.grain.clone(),
            audits: model.def.header.audits.clone(),
            session: model.def.header.session.clone(),
            raw_props: model.def.header.raw_props.clone(),
            span: model.def.header.span,
        },
        query: model.def.query.as_ref().map(|q| strip_query(q, true)),
        span: model.def.span,
    };
    let meta_norm = normalize_file(&[FileItem::Model(Box::new(meta_model))]);
    let meta_hash = sha256_hex(meta_norm.as_bytes());

    let snapshot_input = format!(
        "{}:{data_hash}:{physical_hash}",
        model.canonical_name.display_fqn()
    );
    let snapshot_id = sha256_hex(snapshot_input.as_bytes());

    ModelFingerprints {
        snapshot_id,
        data_hash,
        physical_hash,
        meta_hash,
    }
}
