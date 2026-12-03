use std::collections::{BTreeMap, BTreeSet};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_catalog_gravitino::JsonValue;
use karst_exec::{rollback_environment, EnvStrategyKind, RollbackConfig};
use karst_semantics::{classify_model_diff, ModelSnapshotSummary, StorageTarget};
use karst_state::{format_utc_timestamp, open_state_store, EnvBindingRecord};

use crate::common::*;

pub(crate) fn cmd_status(flags: &[String]) {
    let mut env_name = "dev".to_string();
    let mut state_path: Option<String> = None;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_name = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db_path) = state_path else {
        eprintln!("error: `status` requires `--state <db|postgres://...>`");
        process::exit(2);
    };

    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });

    let Some(env_rec) = store.get_environment(&env_name).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    }) else {
        println!("Environment `{env_name}` has not been initialized in {db_path}.");
        return;
    };

    println!(
        "Environment `{}` (epoch={}, active_plan={})",
        env_rec.env_name,
        env_rec.env_epoch,
        env_rec.active_plan_id.as_deref().unwrap_or("none")
    );
    let bindings = store
        .get_environment_bindings(&env_name)
        .unwrap_or_default();
    for b in bindings {
        println!(
            "  - {} -> snapshot={}.. (view_cutoff={})",
            b.model_name,
            &b.snapshot_id[..12.min(b.snapshot_id.len())],
            b.view_cutoff_ts
                .map_or_else(|| "none".to_string(), |t| t.to_string())
        );
        for tier in ["primary", "hot", "cold"] {
            if let Ok(ivs) = store.get_intervals(&b.snapshot_id, tier) {
                if !ivs.is_empty() {
                    let rendered: Vec<String> =
                        ivs.ranges().iter().map(ToString::to_string).collect();
                    println!("      intervals[{tier}]: {}", rendered.join(", "));
                }
            }
        }
    }
}

pub(crate) fn cmd_envs(flags: &[String]) {
    let mut state_path: Option<String> = None;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }
    let Some(db_path) = state_path else {
        eprintln!("error: `envs` requires `--state <db|postgres://...>`");
        process::exit(2);
    };
    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let envs = store.list_environments().unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    if envs.is_empty() {
        println!("No environments recorded in {db_path}.");
        return;
    }
    println!("Environments ({}):", envs.len());
    for e in envs {
        let exp = e
            .expires_at
            .map_or_else(|| "never".to_string(), format_utc_timestamp);
        println!(
            "  - {}  epoch={}  active_plan={}  expires_at={exp}",
            e.env_name,
            e.env_epoch,
            e.active_plan_id.as_deref().unwrap_or("none")
        );
    }
}

pub(crate) fn cmd_history(flags: &[String]) {
    let mut env_name = "dev".to_string();
    let mut state_path: Option<String> = None;
    let mut limit: usize = 20;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_name = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--limit" => {
                if let Some(v) = flags
                    .get(i + 1)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                {
                    limit = v;
                    i += 2;
                } else {
                    eprintln!("error: `--limit` requires a positive integer");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db_path) = state_path else {
        eprintln!("error: `history` requires `--state <db|postgres://...>`");
        process::exit(2);
    };
    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let plans = store.list_plans(&env_name, limit).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    if plans.is_empty() {
        println!("No plans recorded for environment `{env_name}` in {db_path}.");
        return;
    }
    println!("Plan history for `{env_name}` ({} entry(s)):", plans.len());
    for p in plans {
        println!(
            "  - {}  status={}  base_epoch={}  created_at={}",
            p.plan_id,
            p.status,
            p.base_env_epoch,
            format_utc_timestamp(p.created_at)
        );
    }
}

pub(crate) fn cmd_rollback(flags: &[String]) {
    let mut env_name = "dev".to_string();
    let mut state_path: Option<String> = None;
    let mut target_plan_id: Option<String> = None;
    let mut strategy = EnvStrategyKind::DorisView;
    let mut dry_run = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--env" => {
                env_name = next_val();
                i += 2;
            }
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--to-plan" => {
                target_plan_id = Some(next_val());
                i += 2;
            }
            "--strategy" => {
                let v = next_val();
                strategy = match v.to_ascii_lowercase().as_str() {
                    "doris_view" => EnvStrategyKind::DorisView,
                    "iceberg_wap" | "iceberg_branch_wap" => EnvStrategyKind::IcebergBranchWap {
                        branch_prefix: "wap".to_string(),
                    },
                    other => {
                        eprintln!(
                            "error: unknown strategy `{other}` (expected doris_view or iceberg_wap)"
                        );
                        process::exit(2);
                    }
                };
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db_path) = state_path else {
        eprintln!("error: `rollback` requires `--state <db|postgres://...>`");
        process::exit(2);
    };
    if !dry_run && doris.host.is_none() {
        eprintln!("error: `rollback` requires either `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let mut exec = open_executor(dry_run, &doris);

    let report = rollback_environment(
        exec.as_mut(),
        store.as_ref(),
        &RollbackConfig {
            env_name,
            target_plan_id,
            strategy,
            now_ts,
        },
    )
    .unwrap_or_else(|e| {
        eprintln!("rollback error: {e}");
        process::exit(1);
    });

    println!(
        "Rolled back `{}` to plan {} ({}): env_epoch={}, bindings={} (rollback_plan={})",
        report.env_name,
        report.to_plan_id,
        if dry_run { "dry-run" } else { "live" },
        report.new_env_epoch,
        report.bindings_restored,
        report.rollback_plan_id
    );
}

pub(crate) fn cmd_expire_env(flags: &[String]) {
    let mut env_name: Option<String> = None;
    let mut state_path: Option<String> = None;
    let mut ttl_secs: i64 = 0;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_name = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--ttl" => {
                if let Some(v) = flags
                    .get(i + 1)
                    .and_then(|s| s.parse::<i64>().ok())
                    .filter(|v| *v >= 0)
                {
                    ttl_secs = v;
                    i += 2;
                } else {
                    eprintln!("error: `--ttl` requires a non-negative integer number of seconds");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let (Some(db_path), Some(env)) = (state_path, env_name) else {
        eprintln!("error: `expire-env` requires `--state <db|postgres://...>` and `--env <env>`");
        process::exit(2);
    };
    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let expires_at = now_ts + ttl_secs;

    store
        .expire_environment(&env, expires_at, now_ts)
        .unwrap_or_else(|e| {
            eprintln!("expire-env error: {e}");
            process::exit(1);
        });
    println!(
        "Expired environment `{env}` (expires_at={})",
        format_utc_timestamp(expires_at)
    );
}

pub(crate) fn cmd_diff(flags: &[String]) {
    let mut state_path: Option<String> = None;
    let mut from_env: Option<String> = None;
    let mut to_env: Option<String> = None;
    let mut json_output = false;

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--from" => {
                from_env = Some(next_val());
                i += 2;
            }
            "--to" => {
                to_env = Some(next_val());
                i += 2;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let (Some(db_path), Some(from_name), Some(to_name)) = (state_path, from_env, to_env) else {
        eprintln!(
            "error: `diff` requires `--state <db|postgres://...> --from <env_a> --to <env_b>`"
        );
        process::exit(2);
    };

    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let from_rec = store
        .get_environment(&from_name)
        .unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
        .unwrap_or_else(|| {
            eprintln!("error: environment `{from_name}` does not exist in {db_path}");
            process::exit(1);
        });
    let to_rec = store
        .get_environment(&to_name)
        .unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
        .unwrap_or_else(|| {
            eprintln!("error: environment `{to_name}` does not exist in {db_path}");
            process::exit(1);
        });

    let from_bindings: BTreeMap<String, EnvBindingRecord> = store
        .get_environment_bindings(&from_name)
        .unwrap_or_default()
        .into_iter()
        .map(|b| (b.model_name.clone(), b))
        .collect();
    let to_bindings: BTreeMap<String, EnvBindingRecord> = store
        .get_environment_bindings(&to_name)
        .unwrap_or_default()
        .into_iter()
        .map(|b| (b.model_name.clone(), b))
        .collect();

    let mut all_models: BTreeSet<String> = BTreeSet::new();
    all_models.extend(from_bindings.keys().cloned());
    all_models.extend(to_bindings.keys().cloned());

    struct DiffEntry {
        model: String,
        status: String,
        from_snapshot: Option<String>,
        to_snapshot: Option<String>,
        added_columns: Vec<String>,
        removed_columns: Vec<String>,
        reason: String,
    }

    let mut entries = Vec::with_capacity(all_models.len());
    for model_name in all_models {
        let from_b = from_bindings.get(&model_name);
        let to_b = to_bindings.get(&model_name);
        match (from_b, to_b) {
            (None, Some(tb)) => {
                entries.push(DiffEntry {
                    model: model_name,
                    status: "added".to_string(),
                    from_snapshot: None,
                    to_snapshot: Some(tb.snapshot_id.clone()),
                    added_columns: Vec::new(),
                    removed_columns: Vec::new(),
                    reason: "model added in target environment".to_string(),
                });
            }
            (Some(fb), None) => {
                entries.push(DiffEntry {
                    model: model_name,
                    status: "removed".to_string(),
                    from_snapshot: Some(fb.snapshot_id.clone()),
                    to_snapshot: None,
                    added_columns: Vec::new(),
                    removed_columns: Vec::new(),
                    reason: "model removed in target environment".to_string(),
                });
            }
            (Some(fb), Some(tb)) if fb.snapshot_id == tb.snapshot_id => {
                entries.push(DiffEntry {
                    model: model_name,
                    status: "no_change".to_string(),
                    from_snapshot: Some(fb.snapshot_id.clone()),
                    to_snapshot: Some(tb.snapshot_id.clone()),
                    added_columns: Vec::new(),
                    removed_columns: Vec::new(),
                    reason: "identical snapshot".to_string(),
                });
            }
            (Some(fb), Some(tb)) => {
                let from_snap = store.get_snapshot(&fb.snapshot_id).ok().flatten();
                let to_snap = store.get_snapshot(&tb.snapshot_id).ok().flatten();
                match (from_snap, to_snap) {
                    (Some(fs), Some(ts)) => {
                        let from_cols = deserialize_schema_tsv(&fs.schema_json);
                        let to_cols = deserialize_schema_tsv(&ts.schema_json);
                        let from_names: BTreeSet<String> = from_cols
                            .iter()
                            .map(|c| c.name.to_ascii_lowercase())
                            .collect();
                        let to_names: BTreeSet<String> = to_cols
                            .iter()
                            .map(|c| c.name.to_ascii_lowercase())
                            .collect();
                        let added_columns: Vec<String> = to_cols
                            .iter()
                            .filter(|c| !from_names.contains(&c.name.to_ascii_lowercase()))
                            .map(|c| c.name.clone())
                            .collect();
                        let removed_columns: Vec<String> = from_cols
                            .iter()
                            .filter(|c| !to_names.contains(&c.name.to_ascii_lowercase()))
                            .map(|c| c.name.clone())
                            .collect();

                        let target = match ts.storage_kind.to_ascii_lowercase().as_str() {
                            "iceberg" => StorageTarget::Iceberg { format_version: 2 },
                            "hybrid_tiered" => StorageTarget::HybridTiered {
                                iceberg_format_version: 2,
                            },
                            _ => StorageTarget::DorisInternal,
                        };
                        let old_summary = ModelSnapshotSummary {
                            data_hash: fs.data_hash,
                            physical_hash: fs.physical_hash,
                            meta_hash: fs.meta_hash,
                            storage: None,
                            columns: from_cols,
                        };
                        let new_summary = ModelSnapshotSummary {
                            data_hash: ts.data_hash,
                            physical_hash: ts.physical_hash,
                            meta_hash: ts.meta_hash,
                            storage: None,
                            columns: to_cols,
                        };
                        let report = classify_model_diff(&old_summary, &new_summary, target);
                        entries.push(DiffEntry {
                            model: model_name,
                            status: report.category.as_str().to_string(),
                            from_snapshot: Some(fb.snapshot_id.clone()),
                            to_snapshot: Some(tb.snapshot_id.clone()),
                            added_columns,
                            removed_columns,
                            reason: report.reasons.join("; "),
                        });
                    }
                    _ => {
                        entries.push(DiffEntry {
                            model: model_name,
                            status: "changed".to_string(),
                            from_snapshot: Some(fb.snapshot_id.clone()),
                            to_snapshot: Some(tb.snapshot_id.clone()),
                            added_columns: Vec::new(),
                            removed_columns: Vec::new(),
                            reason: "snapshot metadata unavailable".to_string(),
                        });
                    }
                }
            }
            (None, None) => {}
        }
    }

    if json_output {
        let model_objs: Vec<JsonValue> = entries
            .into_iter()
            .map(|e| {
                let mut m = BTreeMap::new();
                m.insert("model".to_string(), JsonValue::String(e.model));
                m.insert("status".to_string(), JsonValue::String(e.status));
                m.insert(
                    "from_snapshot".to_string(),
                    e.from_snapshot.map_or(JsonValue::Null, JsonValue::String),
                );
                m.insert(
                    "to_snapshot".to_string(),
                    e.to_snapshot.map_or(JsonValue::Null, JsonValue::String),
                );
                m.insert(
                    "added_columns".to_string(),
                    JsonValue::Array(e.added_columns.into_iter().map(JsonValue::String).collect()),
                );
                m.insert(
                    "removed_columns".to_string(),
                    JsonValue::Array(
                        e.removed_columns
                            .into_iter()
                            .map(JsonValue::String)
                            .collect(),
                    ),
                );
                m.insert("reason".to_string(), JsonValue::String(e.reason));
                JsonValue::Object(m)
            })
            .collect();
        let mut root_obj = BTreeMap::new();
        root_obj.insert("from_env".to_string(), JsonValue::String(from_name));
        root_obj.insert("from_epoch".to_string(), JsonValue::Int(from_rec.env_epoch));
        root_obj.insert("to_env".to_string(), JsonValue::String(to_name));
        root_obj.insert("to_epoch".to_string(), JsonValue::Int(to_rec.env_epoch));
        root_obj.insert("models".to_string(), JsonValue::Array(model_objs));
        println!("{}", JsonValue::Object(root_obj).to_json_string());
        return;
    }

    println!(
        "Environment Diff: `{from_name}` (epoch={}) -> `{to_name}` (epoch={})",
        from_rec.env_epoch, to_rec.env_epoch
    );
    for e in entries {
        let from_short = e
            .from_snapshot
            .as_deref()
            .map_or("none", |s| &s[..12.min(s.len())]);
        let to_short = e
            .to_snapshot
            .as_deref()
            .map_or("none", |s| &s[..12.min(s.len())]);
        let mut details = Vec::new();
        if !e.added_columns.is_empty() {
            details.push(format!("+cols:[{}]", e.added_columns.join(", ")));
        }
        if !e.removed_columns.is_empty() {
            details.push(format!("-cols:[{}]", e.removed_columns.join(", ")));
        }
        if !e.reason.is_empty() {
            details.push(e.reason);
        }
        println!(
            "  - {} => {} ({from_short} -> {to_short}; {})",
            e.model,
            e.status,
            details.join(", ")
        );
    }
}
