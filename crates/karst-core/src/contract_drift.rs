//! Schema contract drift detector comparing declared Protobuf / Atlas HCL / `catalog.toml`
//! contracts against compiled `.ksql` models or offline DDL migrations.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use karst_semantics::{
    types_equivalent_for_target, CanonicalTableRef, CatalogSnapshot, ColumnMeta, DataType,
    StorageKind, StorageTarget,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnTypeMismatch {
    pub column: String,
    pub expected_type: String,
    pub actual_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnNullabilityMismatch {
    pub column: String,
    pub expected_nullable: bool,
    pub actual_nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyOrderMismatch {
    pub expected_keys: Vec<String>,
    pub actual_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableContractDiff {
    pub table: String,
    pub storage: String,
    pub missing_columns: Vec<String>,
    pub extra_columns: Vec<String>,
    pub type_mismatches: Vec<ColumnTypeMismatch>,
    pub nullability_mismatches: Vec<ColumnNullabilityMismatch>,
    pub unique_key_mismatch: Option<KeyOrderMismatch>,
}

impl TableContractDiff {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.missing_columns.is_empty()
            && self.extra_columns.is_empty()
            && self.type_mismatches.is_empty()
            && self.nullability_mismatches.is_empty()
            && self.unique_key_mismatch.is_none()
    }

    #[must_use]
    pub fn has_breaking_drift(&self) -> bool {
        !self.missing_columns.is_empty()
            || !self.type_mismatches.is_empty()
            || self.unique_key_mismatch.is_some()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContractDriftReport {
    pub matched_tables: usize,
    pub missing_tables: Vec<String>,
    pub extra_tables: Vec<String>,
    pub table_diffs: Vec<TableContractDiff>,
}

impl ContractDriftReport {
    #[must_use]
    pub fn has_breaking_drift(&self) -> bool {
        !self.missing_tables.is_empty()
            || self
                .table_diffs
                .iter()
                .any(TableContractDiff::has_breaking_drift)
    }

    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.missing_tables.is_empty()
            && self.extra_tables.is_empty()
            && self.table_diffs.is_empty()
    }

    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::from("{\n");
        let _ = writeln!(out, "  \"matched_tables\": {},", self.matched_tables);
        let _ = writeln!(
            out,
            "  \"has_breaking_drift\": {},",
            self.has_breaking_drift()
        );
        let _ = writeln!(out, "  \"is_clean\": {},", self.is_clean());
        write_string_array(&mut out, "  ", "missing_tables", &self.missing_tables);
        out.push_str(",\n");
        write_string_array(&mut out, "  ", "extra_tables", &self.extra_tables);
        out.push_str(",\n");
        out.push_str("  \"table_diffs\": [");
        if !self.table_diffs.is_empty() {
            out.push('\n');
            for (idx, td) in self.table_diffs.iter().enumerate() {
                if idx > 0 {
                    out.push_str(",\n");
                }
                out.push_str("    {\n");
                let _ = writeln!(out, "      \"table\": \"{}\",", escape_json(&td.table));
                let _ = writeln!(out, "      \"storage\": \"{}\",", escape_json(&td.storage));
                write_string_array(&mut out, "      ", "missing_columns", &td.missing_columns);
                out.push_str(",\n");
                write_string_array(&mut out, "      ", "extra_columns", &td.extra_columns);
                out.push_str(",\n");
                out.push_str("      \"type_mismatches\": [");
                if !td.type_mismatches.is_empty() {
                    out.push('\n');
                    for (m_idx, tm) in td.type_mismatches.iter().enumerate() {
                        if m_idx > 0 {
                            out.push_str(",\n");
                        }
                        let _ = write!(
                            out,
                            "        {{\"column\": \"{}\", \"expected_type\": \"{}\", \"actual_type\": \"{}\"}}",
                            escape_json(&tm.column),
                            escape_json(&tm.expected_type),
                            escape_json(&tm.actual_type)
                        );
                    }
                    out.push_str("\n      ");
                }
                out.push_str("],\n");
                out.push_str("      \"nullability_mismatches\": [");
                if !td.nullability_mismatches.is_empty() {
                    out.push('\n');
                    for (n_idx, nm) in td.nullability_mismatches.iter().enumerate() {
                        if n_idx > 0 {
                            out.push_str(",\n");
                        }
                        let _ = write!(
                            out,
                            "        {{\"column\": \"{}\", \"expected_nullable\": {}, \"actual_nullable\": {}}}",
                            escape_json(&nm.column),
                            nm.expected_nullable,
                            nm.actual_nullable
                        );
                    }
                    out.push_str("\n      ");
                }
                if let Some(km) = &td.unique_key_mismatch {
                    out.push_str("],\n");
                    out.push_str("      \"unique_key_mismatch\": {\n");
                    write_string_array(&mut out, "        ", "expected_keys", &km.expected_keys);
                    out.push_str(",\n");
                    write_string_array(&mut out, "        ", "actual_keys", &km.actual_keys);
                    out.push_str("\n      }\n");
                } else {
                    out.push_str("]\n");
                }
                out.push_str("    }");
            }
            out.push_str("\n  ");
        }
        out.push_str("]\n}");
        out
    }
}

fn storage_label(kind: StorageKind) -> &'static str {
    match kind {
        StorageKind::DorisInternal => "doris_internal",
        StorageKind::Iceberg => "iceberg",
        StorageKind::Hive => "hive",
        StorageKind::Paimon => "paimon",
        StorageKind::Jdbc => "jdbc",
    }
}

/// Compare actual column definitions against an expected contract table.
#[must_use]
pub fn diff_table_against_contract(
    table_fqn: &str,
    storage: StorageKind,
    expected_cols: &[ColumnMeta],
    actual_cols: &[ColumnMeta],
) -> TableContractDiff {
    let empty_keys = BTreeSet::new();
    diff_table_against_contract_with_keys(
        table_fqn,
        storage,
        expected_cols,
        actual_cols,
        &empty_keys,
    )
}

fn diff_table_against_contract_with_keys(
    table_fqn: &str,
    storage: StorageKind,
    expected_cols: &[ColumnMeta],
    actual_cols: &[ColumnMeta],
    key_cols: &BTreeSet<String>,
) -> TableContractDiff {
    let target = if storage == StorageKind::Iceberg {
        StorageTarget::Iceberg { format_version: 2 }
    } else {
        StorageTarget::DorisInternal
    };

    let mut actual_map: BTreeMap<String, &ColumnMeta> = BTreeMap::new();
    for col in actual_cols {
        actual_map.insert(col.name.to_ascii_lowercase(), col);
    }

    let mut expected_keys = BTreeSet::new();
    let mut missing_columns = Vec::new();
    let mut extra_columns = Vec::new();
    let mut type_mismatches = Vec::new();
    let mut nullability_mismatches = Vec::new();

    for exp in expected_cols {
        let key = exp.name.to_ascii_lowercase();
        expected_keys.insert(key.clone());
        match actual_map.get(&key) {
            None => missing_columns.push(exp.name.clone()),
            Some(act) => {
                if !types_equivalent_for_target(&exp.data_type, &act.data_type, target) {
                    type_mismatches.push(ColumnTypeMismatch {
                        column: exp.name.clone(),
                        expected_type: exp.data_type.display_sql(),
                        actual_type: act.data_type.display_sql(),
                    });
                }
                let is_key_col = key_cols.contains(&key);
                let is_complex = matches!(
                    exp.data_type,
                    DataType::Array(_) | DataType::Map(_, _) | DataType::Struct(_)
                );
                let evolution_compatible_nullable = !is_key_col
                    && !exp.nullable
                    && act.nullable
                    && (storage == StorageKind::Iceberg || is_complex);
                if exp.nullable != act.nullable && !evolution_compatible_nullable {
                    nullability_mismatches.push(ColumnNullabilityMismatch {
                        column: exp.name.clone(),
                        expected_nullable: exp.nullable,
                        actual_nullable: act.nullable,
                    });
                }
            }
        }
    }

    for act in actual_cols {
        let key = act.name.to_ascii_lowercase();
        if !expected_keys.contains(&key) {
            extra_columns.push(act.name.clone());
        }
    }

    TableContractDiff {
        table: table_fqn.to_string(),
        storage: storage_label(storage).to_string(),
        missing_columns,
        extra_columns,
        type_mismatches,
        nullability_mismatches,
        unique_key_mismatch: None,
    }
}

fn canonical_no_metalake_key(t: &CanonicalTableRef) -> (Option<String>, Option<String>, String) {
    (
        t.catalog.as_deref().map(str::to_ascii_lowercase),
        t.schema.as_deref().map(str::to_ascii_lowercase),
        t.table.to_ascii_lowercase(),
    )
}

fn find_matching_actual<'a>(
    expected_ref: &CanonicalTableRef,
    actual: &'a CatalogSnapshot,
) -> Option<(&'a CanonicalTableRef, &'a karst_semantics::TableMeta)> {
    if let Some((k, v)) = actual.tables.get_key_value(expected_ref) {
        return Some((k, v));
    }
    let exp_key = canonical_no_metalake_key(expected_ref);
    actual
        .tables
        .iter()
        .find(|(k, _)| canonical_no_metalake_key(k) == exp_key)
}

/// Match `text` against a simple `*` / `?` wildcard `pattern` (both pre-lowercased).
fn matches_glob(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Match a table's FQN (`catalog.schema.table`) or bare `table` name against a
/// case-insensitive glob `pattern` (`*` and `?` supported). Patterns containing `.`
/// match against the full qualified name; bare patterns match either form.
#[must_use]
pub fn matches_table_pattern(table_fqn: &str, bare_table: &str, pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return false;
    }
    let pat = trimmed.to_ascii_lowercase();
    let fqn = table_fqn.to_ascii_lowercase();
    if pat.contains('.') {
        matches_glob(&fqn, &pat)
    } else {
        let bare = bare_table.to_ascii_lowercase();
        matches_glob(&fqn, &pat) || matches_glob(&bare, &pat)
    }
}

fn is_table_ignored(table_ref: &CanonicalTableRef, ignore_patterns: &[String]) -> bool {
    if ignore_patterns.is_empty() {
        return false;
    }
    let fqn = table_ref.display_fqn();
    ignore_patterns
        .iter()
        .any(|pat| matches_table_pattern(&fqn, &table_ref.table, pat))
}

/// Compare an expected contract `CatalogSnapshot` against an actual `CatalogSnapshot`.
#[must_use]
pub fn diff_catalog_snapshots(
    expected: &CatalogSnapshot,
    actual: &CatalogSnapshot,
) -> ContractDriftReport {
    diff_catalog_snapshots_with_ignore(expected, actual, &[])
}

/// Compare an expected contract `CatalogSnapshot` against an actual `CatalogSnapshot`,
/// skipping any expected or extra table matching `ignore_patterns`.
#[must_use]
pub fn diff_catalog_snapshots_with_ignore(
    expected: &CatalogSnapshot,
    actual: &CatalogSnapshot,
    ignore_patterns: &[String],
) -> ContractDriftReport {
    let mut matched_tables = 0usize;
    let mut missing_tables = Vec::new();
    let mut table_diffs = Vec::new();
    let mut matched_actual_keys = BTreeSet::new();

    for (exp_ref, exp_meta) in &expected.tables {
        if is_table_ignored(exp_ref, ignore_patterns) {
            continue;
        }
        match find_matching_actual(exp_ref, actual) {
            None => missing_tables.push(exp_ref.display_fqn()),
            Some((act_ref, act_meta)) => {
                matched_actual_keys.insert(act_ref.clone());
                if is_table_ignored(act_ref, ignore_patterns) {
                    continue;
                }
                let parse_ordered_keys = |meta: &karst_semantics::TableMeta| -> Vec<String> {
                    meta.properties
                        .get("unique_key_columns")
                        .map(|raw| {
                            raw.split(',')
                                .map(|s| s.trim().to_ascii_lowercase())
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let exp_keys = parse_ordered_keys(exp_meta);
                let act_keys = parse_ordered_keys(act_meta);
                let key_cols: BTreeSet<String> = exp_keys.iter().cloned().collect();
                let mut diff = diff_table_against_contract_with_keys(
                    &exp_ref.display_fqn(),
                    exp_meta.storage,
                    &exp_meta.columns,
                    &act_meta.columns,
                    &key_cols,
                );
                if !exp_keys.is_empty() && !act_keys.is_empty() && exp_keys != act_keys {
                    diff.unique_key_mismatch = Some(KeyOrderMismatch {
                        expected_keys: exp_keys,
                        actual_keys: act_keys,
                    });
                }
                if diff.is_empty() {
                    matched_tables += 1;
                } else {
                    table_diffs.push(diff);
                }
            }
        }
    }

    let mut extra_tables = Vec::new();
    for act_ref in actual.tables.keys() {
        if !matched_actual_keys.contains(act_ref) && !is_table_ignored(act_ref, ignore_patterns) {
            extra_tables.push(act_ref.display_fqn());
        }
    }

    ContractDriftReport {
        matched_tables,
        missing_tables,
        extra_tables,
        table_diffs,
    }
}

fn write_string_array(out: &mut String, indent: &str, key: &str, items: &[String]) {
    let _ = write!(out, "{indent}\"{key}\": [");
    if !items.is_empty() {
        for (idx, item) in items.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "\"{}\"", escape_json(item));
        }
    }
    out.push(']');
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}
