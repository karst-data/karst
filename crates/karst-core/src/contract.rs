//! Output-schema contract lockfile serialization and breaking-change gate (`karst contract check`).

use std::collections::BTreeMap;

use karst_semantics::{
    classify_model_diff, is_safe_type_widening, parse_data_type, types_equivalent_for_target,
    ChangeCategory, ColumnMeta, DataType, ModelSnapshotSummary, StorageTarget,
};

use crate::bundle::CompiledBundle;
use crate::json::{parse_json, JsonValue};

pub const CONTRACT_LOCK_API_VERSION_V1: &str = "karst.dev/contract-lock/v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractColumn {
    pub name: String,
    pub data_type: Option<String>,
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractObject {
    pub name: String,
    pub fqn: String,
    pub kind: String,
    pub tier: String,
    pub lifecycle: String,
    pub contract: String,
    pub output_columns: Vec<ContractColumn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractLock {
    pub api_version: String,
    pub objects: Vec<ContractObject>,
}

impl ContractLock {
    /// Build a deterministic `ContractLock` snapshot from a compiled bundle.
    #[must_use]
    pub fn from_bundle(bundle: &CompiledBundle) -> Self {
        let mut objects: Vec<ContractObject> = bundle
            .manifest
            .objects
            .iter()
            .map(|obj| ContractObject {
                name: obj.name.clone(),
                fqn: obj.fqn.clone(),
                kind: obj.kind.clone(),
                tier: obj.tier.clone(),
                lifecycle: obj.lifecycle.clone(),
                contract: obj.contract.clone(),
                output_columns: obj
                    .output_columns
                    .iter()
                    .map(|c| ContractColumn {
                        name: c.name.clone(),
                        data_type: c.data_type.clone(),
                        nullable: c.nullable,
                    })
                    .collect(),
            })
            .collect();
        objects.sort_by(|a, b| a.fqn.cmp(&b.fqn));
        Self {
            api_version: CONTRACT_LOCK_API_VERSION_V1.to_string(),
            objects,
        }
    }

    #[must_use]
    pub fn to_json_value(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert(
            "api_version".to_string(),
            JsonValue::String(self.api_version.clone()),
        );
        let objs: Vec<JsonValue> = self
            .objects
            .iter()
            .map(|o| {
                let mut m = BTreeMap::new();
                m.insert("name".to_string(), JsonValue::String(o.name.clone()));
                m.insert("fqn".to_string(), JsonValue::String(o.fqn.clone()));
                m.insert("kind".to_string(), JsonValue::String(o.kind.clone()));
                m.insert("tier".to_string(), JsonValue::String(o.tier.clone()));
                m.insert(
                    "lifecycle".to_string(),
                    JsonValue::String(o.lifecycle.clone()),
                );
                m.insert(
                    "contract".to_string(),
                    JsonValue::String(o.contract.clone()),
                );
                let cols: Vec<JsonValue> = o
                    .output_columns
                    .iter()
                    .map(|c| {
                        let mut cm = BTreeMap::new();
                        cm.insert("name".to_string(), JsonValue::String(c.name.clone()));
                        cm.insert(
                            "type".to_string(),
                            c.data_type
                                .as_deref()
                                .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
                        );
                        cm.insert("nullable".to_string(), JsonValue::Bool(c.nullable));
                        JsonValue::Object(cm)
                    })
                    .collect();
                m.insert("output_columns".to_string(), JsonValue::Array(cols));
                JsonValue::Object(m)
            })
            .collect();
        root.insert("objects".to_string(), JsonValue::Array(objs));
        JsonValue::Object(root)
    }

    #[must_use]
    pub fn to_pretty_json(&self) -> String {
        self.to_json_value().to_pretty_json_string()
    }
}

/// Parse either a `karst.dev/contract-lock/v1` lockfile or a `karst.dev/bundle/v1` `manifest.json`.
pub fn parse_contract_lock_json(raw: &str) -> Result<ContractLock, String> {
    let val = parse_json(raw)?;
    let api_version = val
        .get("api_version")
        .and_then(JsonValue::as_str)
        .unwrap_or(CONTRACT_LOCK_API_VERSION_V1)
        .to_string();
    let arr = val
        .get("objects")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "contract JSON is missing `objects` array".to_string())?;

    let mut objects = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let name = item
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("objects[{idx}] is missing `name`"))?
            .to_string();
        let fqn = item
            .get("fqn")
            .and_then(JsonValue::as_str)
            .unwrap_or(&name)
            .to_string();
        let kind = item
            .get("kind")
            .and_then(JsonValue::as_str)
            .unwrap_or("view")
            .to_string();
        let tier = item
            .get("tier")
            .and_then(JsonValue::as_str)
            .unwrap_or("app")
            .to_string();
        let lifecycle = item
            .get("lifecycle")
            .and_then(JsonValue::as_str)
            .unwrap_or("active")
            .to_string();
        let contract = item
            .get("contract")
            .and_then(JsonValue::as_str)
            .unwrap_or_else(|| if tier == "app" { "strict" } else { "relaxed" })
            .to_string();

        let cols_arr = item
            .get("output_columns")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::to_vec)
            .unwrap_or_default();
        let mut output_columns = Vec::with_capacity(cols_arr.len());
        for (cidx, cval) in cols_arr.iter().enumerate() {
            let cname = cval
                .get("name")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| format!("objects[{idx}].output_columns[{cidx}] is missing `name`"))?
                .to_string();
            let ctype = cval
                .get("type")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("UNKNOWN"))
                .map(str::to_string);
            let nullable = cval
                .get("nullable")
                .and_then(JsonValue::as_bool)
                .unwrap_or(true);
            output_columns.push(ContractColumn {
                name: cname,
                data_type: ctype,
                nullable,
            });
        }
        objects.push(ContractObject {
            name,
            fqn,
            kind,
            tier,
            lifecycle,
            contract,
            output_columns,
        });
    }

    Ok(ContractLock {
        api_version,
        objects,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractViolationKind {
    RemovedObject,
    RemovedColumn,
    IncompatibleType,
    NullabilityWidened,
}

impl ContractViolationKind {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::RemovedObject => "removed_object",
            Self::RemovedColumn => "removed_column",
            Self::IncompatibleType => "incompatible_type",
            Self::NullabilityWidened => "nullability_widened",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractFinding {
    pub object: String,
    pub tier: String,
    pub contract: String,
    pub kind: ContractViolationKind,
    pub column: Option<String>,
    pub message: String,
    pub blocking: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractNotice {
    pub object: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractCheckReport {
    pub passed: bool,
    pub checked_objects: usize,
    pub violations: Vec<ContractFinding>,
    pub warnings: Vec<ContractFinding>,
    pub notices: Vec<ContractNotice>,
}

impl ContractCheckReport {
    #[must_use]
    pub fn to_json_value(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert("passed".to_string(), JsonValue::Bool(self.passed));
        root.insert(
            "checked_objects".to_string(),
            JsonValue::Int(i64::try_from(self.checked_objects).unwrap_or(i64::MAX)),
        );
        root.insert(
            "violations".to_string(),
            JsonValue::Array(self.violations.iter().map(finding_to_json).collect()),
        );
        root.insert(
            "warnings".to_string(),
            JsonValue::Array(self.warnings.iter().map(finding_to_json).collect()),
        );
        root.insert(
            "notices".to_string(),
            JsonValue::Array(
                self.notices
                    .iter()
                    .map(|n| {
                        let mut m = BTreeMap::new();
                        m.insert("object".to_string(), JsonValue::String(n.object.clone()));
                        m.insert("message".to_string(), JsonValue::String(n.message.clone()));
                        JsonValue::Object(m)
                    })
                    .collect(),
            ),
        );
        JsonValue::Object(root)
    }

    #[must_use]
    pub fn to_pretty_json(&self) -> String {
        self.to_json_value().to_pretty_json_string()
    }
}

fn finding_to_json(f: &ContractFinding) -> JsonValue {
    let mut m = BTreeMap::new();
    m.insert("object".to_string(), JsonValue::String(f.object.clone()));
    m.insert("tier".to_string(), JsonValue::String(f.tier.clone()));
    m.insert(
        "contract".to_string(),
        JsonValue::String(f.contract.clone()),
    );
    m.insert(
        "kind".to_string(),
        JsonValue::String(f.kind.as_str().to_string()),
    );
    m.insert(
        "column".to_string(),
        f.column
            .as_deref()
            .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
    );
    m.insert("message".to_string(), JsonValue::String(f.message.clone()));
    m.insert("blocking".to_string(), JsonValue::Bool(f.blocking));
    JsonValue::Object(m)
}

/// Compare `current` output schemas against `baseline` using `karst-semantics::classify_model_diff`
/// and `is_safe_type_widening`.
#[must_use]
pub fn check_contract(
    baseline: &ContractLock,
    current: &ContractLock,
    tier_filter: Option<&str>,
    strict: bool,
) -> ContractCheckReport {
    let matches_tier =
        |tier: &str| tier_filter.is_none_or(|tf| tier.eq_ignore_ascii_case(tf.trim()));

    let base_map: BTreeMap<String, &ContractObject> = baseline
        .objects
        .iter()
        .filter(|o| matches_tier(&o.tier))
        .map(|o| (o.fqn.to_ascii_lowercase(), o))
        .collect();
    let curr_map: BTreeMap<String, &ContractObject> = current
        .objects
        .iter()
        .filter(|o| matches_tier(&o.tier))
        .map(|o| (o.fqn.to_ascii_lowercase(), o))
        .collect();

    let mut violations = Vec::new();
    let mut warnings = Vec::new();
    let mut notices = Vec::new();
    let mut checked_objects = 0usize;

    for (key, base_obj) in &base_map {
        checked_objects += 1;
        let is_blocking = strict || !base_obj.contract.eq_ignore_ascii_case("relaxed");
        let Some(curr_obj) = curr_map.get(key) else {
            if base_obj.lifecycle.eq_ignore_ascii_case("deprecated") {
                notices.push(ContractNotice {
                    object: base_obj.fqn.clone(),
                    message: "deprecated object removed cleanly".to_string(),
                });
            } else {
                let finding = ContractFinding {
                    object: base_obj.fqn.clone(),
                    tier: base_obj.tier.clone(),
                    contract: base_obj.contract.clone(),
                    kind: ContractViolationKind::RemovedObject,
                    column: None,
                    message: format!(
                        "active object `{}` was removed without prior `deprecated` lifecycle",
                        base_obj.fqn
                    ),
                    blocking: is_blocking,
                };
                if is_blocking {
                    violations.push(finding);
                } else {
                    warnings.push(finding);
                }
            }
            continue;
        };

        let obj_blocking = strict
            || !curr_obj.contract.eq_ignore_ascii_case("relaxed")
            || !base_obj.contract.eq_ignore_ascii_case("relaxed");
        check_object_columns(
            base_obj,
            curr_obj,
            obj_blocking,
            &mut violations,
            &mut warnings,
            &mut notices,
        );
    }

    for (key, curr_obj) in &curr_map {
        if !base_map.contains_key(key) {
            checked_objects += 1;
            notices.push(ContractNotice {
                object: curr_obj.fqn.clone(),
                message: format!("new object `{}` added", curr_obj.fqn),
            });
        }
    }

    ContractCheckReport {
        passed: violations.is_empty(),
        checked_objects,
        violations,
        warnings,
        notices,
    }
}

fn to_snapshot_summary(obj: &ContractObject) -> ModelSnapshotSummary {
    let mut data_buf = String::new();
    let columns: Vec<ColumnMeta> = obj
        .output_columns
        .iter()
        .map(|c| {
            let dt = c
                .data_type
                .as_deref()
                .and_then(parse_data_type)
                .unwrap_or(DataType::String);
            data_buf.push_str(&c.name.to_ascii_lowercase());
            data_buf.push(':');
            data_buf.push_str(&dt.display_sql());
            data_buf.push(':');
            data_buf.push_str(if c.nullable { "null" } else { "not_null" });
            data_buf.push(';');
            ColumnMeta {
                name: c.name.clone(),
                data_type: dt,
                nullable: c.nullable,
                comment: None,
                field_id: None,
            }
        })
        .collect();
    ModelSnapshotSummary {
        data_hash: data_buf,
        physical_hash: String::new(),
        meta_hash: String::new(),
        storage: None,
        columns,
    }
}

fn check_object_columns(
    base_obj: &ContractObject,
    curr_obj: &ContractObject,
    is_blocking: bool,
    violations: &mut Vec<ContractFinding>,
    warnings: &mut Vec<ContractFinding>,
    notices: &mut Vec<ContractNotice>,
) {
    let old_summary = to_snapshot_summary(base_obj);
    let new_summary = to_snapshot_summary(curr_obj);
    let diff = classify_model_diff(&old_summary, &new_summary, StorageTarget::DorisInternal);

    let mut push_finding = |finding: ContractFinding| {
        if is_blocking {
            violations.push(finding);
        } else {
            warnings.push(finding);
        }
    };

    for col in &diff.removed_columns {
        push_finding(ContractFinding {
            object: curr_obj.fqn.clone(),
            tier: curr_obj.tier.clone(),
            contract: curr_obj.contract.clone(),
            kind: ContractViolationKind::RemovedColumn,
            column: Some(col.clone()),
            message: format!(
                "column `{col}` was removed or renamed on `{}`",
                curr_obj.fqn
            ),
            blocking: is_blocking,
        });
    }

    for (col_name, old_dt, new_dt) in &diff.changed_types {
        let base_known = base_obj
            .output_columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
            .is_some_and(|c| c.data_type.is_some());
        let curr_known = curr_obj
            .output_columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
            .is_some_and(|c| c.data_type.is_some());

        if !base_known || !curr_known {
            if base_known && !curr_known {
                push_finding(ContractFinding {
                    object: curr_obj.fqn.clone(),
                    tier: curr_obj.tier.clone(),
                    contract: curr_obj.contract.clone(),
                    kind: ContractViolationKind::IncompatibleType,
                    column: Some(col_name.clone()),
                    message: format!(
                        "column `{col_name}` on `{}` lost inferred type (was `{old_dt}`)",
                        curr_obj.fqn
                    ),
                    blocking: is_blocking,
                });
            }
            continue;
        }

        if types_equivalent_for_target(new_dt, old_dt, StorageTarget::DorisInternal)
            || is_safe_type_widening(old_dt, new_dt)
        {
            notices.push(ContractNotice {
                object: curr_obj.fqn.clone(),
                message: format!(
                    "column `{col_name}` safely widened: {} -> {}",
                    old_dt.display_sql(),
                    new_dt.display_sql()
                ),
            });
        } else {
            push_finding(ContractFinding {
                object: curr_obj.fqn.clone(),
                tier: curr_obj.tier.clone(),
                contract: curr_obj.contract.clone(),
                kind: ContractViolationKind::IncompatibleType,
                column: Some(col_name.clone()),
                message: format!(
                    "column `{col_name}` on `{}` has incompatible/narrowed type: {} -> {}",
                    curr_obj.fqn,
                    old_dt.display_sql(),
                    new_dt.display_sql()
                ),
                blocking: is_blocking,
            });
        }
    }

    let curr_cols_by_lc: BTreeMap<String, &ContractColumn> = curr_obj
        .output_columns
        .iter()
        .map(|c| (c.name.to_ascii_lowercase(), c))
        .collect();
    for base_col in &base_obj.output_columns {
        if let Some(curr_col) = curr_cols_by_lc.get(&base_col.name.to_ascii_lowercase()) {
            if !base_col.nullable && curr_col.nullable {
                push_finding(ContractFinding {
                    object: curr_obj.fqn.clone(),
                    tier: curr_obj.tier.clone(),
                    contract: curr_obj.contract.clone(),
                    kind: ContractViolationKind::NullabilityWidened,
                    column: Some(curr_col.name.clone()),
                    message: format!(
                        "column `{}` on `{}` widened nullability: NOT NULL -> NULL",
                        curr_col.name, curr_obj.fqn
                    ),
                    blocking: is_blocking,
                });
            } else if base_col.nullable && !curr_col.nullable {
                notices.push(ContractNotice {
                    object: curr_obj.fqn.clone(),
                    message: format!(
                        "column `{}` tightened nullability: NULL -> NOT NULL",
                        curr_col.name
                    ),
                });
            }
        }
    }

    if !diff.added_columns.is_empty() && diff.category != ChangeCategory::NoChange {
        notices.push(ContractNotice {
            object: curr_obj.fqn.clone(),
            message: format!("added column(s): {}", diff.added_columns.join(", ")),
        });
    }
}
