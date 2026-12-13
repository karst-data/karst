//! Breaking vs. non-breaking model snapshot diff classifier.

use std::collections::BTreeMap;

use karst_syntax::ast::{DorisDistribution, DorisKeyModel, IcebergStorageSpec, Ident, StorageSpec};
use karst_syntax::{
    ast::{ModelDef, ModelHeader, ModelKind},
    normalize_file, FileItem,
};

use crate::catalog::ColumnMeta;
use crate::types::{types_equivalent_for_target, DataType, StorageTarget};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeCategory {
    NoChange,
    MetadataOnly,
    OnlineAlter,
    NonBreakingForward,
    ForwardOnly,
    BreakingBackfill,
}

impl ChangeCategory {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoChange => "no_change",
            Self::MetadataOnly => "metadata_only",
            Self::OnlineAlter => "online_alter",
            Self::NonBreakingForward => "non_breaking_forward",
            Self::ForwardOnly => "forward_only",
            Self::BreakingBackfill => "breaking_backfill",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelSnapshotSummary {
    pub data_hash: String,
    pub physical_hash: String,
    pub meta_hash: String,
    pub storage: Option<StorageSpec>,
    pub columns: Vec<ColumnMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDiff {
    pub category: ChangeCategory,
    pub added_columns: Vec<String>,
    pub removed_columns: Vec<String>,
    pub changed_types: Vec<(String, DataType, DataType)>,
    pub reasons: Vec<String>,
}

/// Classify the operational impact between `old` and `new` model snapshots.
#[must_use]
pub fn classify_model_diff(
    old: &ModelSnapshotSummary,
    new: &ModelSnapshotSummary,
    target: StorageTarget,
) -> SchemaDiff {
    let data_changed = old.data_hash != new.data_hash;
    let phys_changed = old.physical_hash != new.physical_hash;
    let meta_changed = old.meta_hash != new.meta_hash;

    if !data_changed && !phys_changed && !meta_changed {
        return SchemaDiff {
            category: ChangeCategory::NoChange,
            added_columns: Vec::new(),
            removed_columns: Vec::new(),
            changed_types: Vec::new(),
            reasons: Vec::new(),
        };
    }

    let old_cols: BTreeMap<String, &ColumnMeta> = old
        .columns
        .iter()
        .map(|c| (c.name.to_ascii_lowercase(), c))
        .collect();
    let new_cols: BTreeMap<String, &ColumnMeta> = new
        .columns
        .iter()
        .map(|c| (c.name.to_ascii_lowercase(), c))
        .collect();

    let mut added_columns = Vec::new();
    let mut removed_columns = Vec::new();
    let mut changed_types = Vec::new();

    for (name, new_col) in &new_cols {
        match old_cols.get(name) {
            None => added_columns.push(new_col.name.clone()),
            Some(old_col) => {
                if !types_equivalent_for_target(&new_col.data_type, &old_col.data_type, target) {
                    changed_types.push((
                        new_col.name.clone(),
                        old_col.data_type.clone(),
                        new_col.data_type.clone(),
                    ));
                }
            }
        }
    }
    for (name, old_col) in &old_cols {
        if !new_cols.contains_key(name) {
            removed_columns.push(old_col.name.clone());
        }
    }

    let mut reasons = Vec::new();
    let mut phys_breaking = false;
    if phys_changed {
        if let Some(reason) = physical_breaking_reason(old.storage.as_ref(), new.storage.as_ref()) {
            phys_breaking = true;
            reasons.push(reason);
        } else {
            reasons.push("online-alterable storage properties or indexes changed".to_string());
        }
    }

    if !removed_columns.is_empty() {
        reasons.push(format!("removed column(s): {}", removed_columns.join(", ")));
    }
    if !changed_types.is_empty() {
        reasons.push(format!(
            "incompatible type change(s) on {}",
            changed_types
                .iter()
                .map(|(c, o, n)| format!("{c}: {o} -> {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let category = if phys_breaking || !removed_columns.is_empty() || !changed_types.is_empty() {
        ChangeCategory::BreakingBackfill
    } else if data_changed {
        if !added_columns.is_empty() {
            let any_non_null = added_columns.iter().any(|c| {
                new_cols
                    .get(&c.to_ascii_lowercase())
                    .is_some_and(|meta| !meta.nullable)
            });
            if any_non_null {
                reasons.push("added non-nullable column(s) require backfill".to_string());
                ChangeCategory::BreakingBackfill
            } else {
                reasons.push(format!(
                    "additive nullable column(s): {}",
                    added_columns.join(", ")
                ));
                ChangeCategory::NonBreakingForward
            }
        } else {
            reasons.push(
                "query logic (`data_hash`) changed without additive-only column diff".to_string(),
            );
            ChangeCategory::BreakingBackfill
        }
    } else if phys_changed {
        ChangeCategory::OnlineAlter
    } else {
        reasons.push("metadata, tags, audits, or execution-only hints changed".to_string());
        ChangeCategory::MetadataOnly
    };

    SchemaDiff {
        category,
        added_columns,
        removed_columns,
        changed_types,
        reasons,
    }
}

/// Classify a snapshot diff while honoring `forward_only` semantics.
/// In `forward_only` mode, immutable Doris/Iceberg physical layout mutations are rejected
/// with a hard error, while query-logic or schema changes downgrade from `BreakingBackfill`
/// to `ForwardOnly` (reusing the existing physical table and carrying prior intervals forward).
pub fn classify_model_diff_with_mode(
    old: &ModelSnapshotSummary,
    new: &ModelSnapshotSummary,
    target: StorageTarget,
    forward_only: bool,
) -> Result<SchemaDiff, String> {
    let mut diff = classify_model_diff(old, new, target);
    if forward_only {
        if old.physical_hash != new.physical_hash {
            if let Some(reason) =
                physical_breaking_reason(old.storage.as_ref(), new.storage.as_ref())
            {
                return Err(format!(
                    "forward-only rejected immutable physical change: {reason}"
                ));
            }
        }
        if diff.category == ChangeCategory::BreakingBackfill {
            diff.category = ChangeCategory::ForwardOnly;
            diff.reasons.push(
                "forward-only mode: reusing physical table and carrying prior intervals forward"
                    .to_string(),
            );
        }
    }
    Ok(diff)
}

fn idents_match(a: &[Ident], b: &[Ident]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.value.eq_ignore_ascii_case(&y.value))
}

fn opt_ident_match(a: Option<&Ident>, b: Option<&Ident>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.value.eq_ignore_ascii_case(&y.value),
        _ => false,
    }
}

fn key_models_equal(a: Option<&DorisKeyModel>, b: Option<&DorisKeyModel>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.key_type == y.key_type && idents_match(&x.columns, &y.columns),
        _ => false,
    }
}

fn distributions_equal(a: Option<&DorisDistribution>, b: Option<&DorisDistribution>) -> bool {
    match (a, b) {
        (None, None) => true,
        (
            Some(DorisDistribution::Hash {
                columns: c1,
                buckets: b1,
            }),
            Some(DorisDistribution::Hash {
                columns: c2,
                buckets: b2,
            }),
        ) => b1 == b2 && idents_match(c1, c2),
        (
            Some(DorisDistribution::Random { buckets: b1 }),
            Some(DorisDistribution::Random { buckets: b2 }),
        ) => b1 == b2,
        _ => false,
    }
}

fn norm_iceberg_partition_by(spec: &IcebergStorageSpec) -> String {
    let dummy = ModelDef {
        header: ModelHeader {
            name: karst_syntax::ast::TableRef {
                parts: Vec::new(),
                span: karst_syntax::Span::new(0, 0),
            },
            kind: ModelKind::Full,
            storage: Some(StorageSpec::Iceberg(IcebergStorageSpec {
                catalog: None,
                partition_by: spec.partition_by.clone(),
                sort_order: Vec::new(),
                properties: Vec::new(),
            })),
            grain: Vec::new(),
            audits: Vec::new(),
            session: Vec::new(),
            raw_props: Vec::new(),
            span: karst_syntax::Span::new(0, 0),
        },
        query: None,
        span: karst_syntax::Span::new(0, 0),
    };
    normalize_file(&[FileItem::Model(Box::new(dummy))])
}

fn physical_breaking_reason(
    old: Option<&StorageSpec>,
    new: Option<&StorageSpec>,
) -> Option<String> {
    match (old, new) {
        (None, None) => None,
        (Some(StorageSpec::Doris(a)), Some(StorageSpec::Doris(b))) => {
            if !key_models_equal(a.key_model.as_ref(), b.key_model.as_ref()) {
                Some("Doris key_model changed (immutable physical layout)".to_string())
            } else if !distributions_equal(a.distributed_by.as_ref(), b.distributed_by.as_ref()) {
                Some("Doris distributed_by changed (immutable physical layout)".to_string())
            } else if a.colocate_with != b.colocate_with {
                Some("Doris colocate_with changed (immutable physical layout)".to_string())
            } else {
                for key in ["function_column.sequence_col", "storage_vault_name"] {
                    let old_val = a
                        .properties
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(key))
                        .map(|(_, v)| v.as_str());
                    let new_val = b
                        .properties
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(key))
                        .map(|(_, v)| v.as_str());
                    if old_val != new_val {
                        return Some(format!(
                            "Doris immutable property `{key}` changed ({old_val:?} -> {new_val:?})"
                        ));
                    }
                }
                None
            }
        }
        (Some(StorageSpec::Iceberg(a)), Some(StorageSpec::Iceberg(b))) => {
            if !opt_ident_match(a.catalog.as_ref(), b.catalog.as_ref())
                || norm_iceberg_partition_by(a) != norm_iceberg_partition_by(b)
            {
                Some("Iceberg catalog or partition_by spec changed".to_string())
            } else {
                None
            }
        }
        (Some(StorageSpec::HybridTiered(a)), Some(StorageSpec::HybridTiered(b))) => {
            if !a
                .watermark_column
                .value
                .eq_ignore_ascii_case(&b.watermark_column.value)
                || a.write_mode != b.write_mode
            {
                Some("HYBRID_TIERED watermark_column or write_mode changed".to_string())
            } else {
                None
            }
        }
        _ => Some("storage backend kind changed".to_string()),
    }
}
