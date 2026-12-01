//! Safe-by-default classification of Doris `/*+ ... */` hints for snapshot hashing.

use karst_syntax::ast::Hint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintClass {
    /// Excluded from `data_hash`, included in `meta_hash`.
    ExecutionOnly,
    /// Included in `data_hash` (safe default for unknown hints / `SET_VAR` keys).
    Semantic,
}

const EXECUTION_ONLY_SET_VAR_KEYS: &[&str] = &[
    "query_timeout",
    "exec_mem_limit",
    "parallel_pipeline_task_num",
    "cloud_cluster",
    "compute_group",
    "workload_group",
    "enable_profile",
];

/// Classify a Doris optimizer/execution hint.
///
/// Unknown `SET_VAR` keys (e.g. `time_zone`, `sql_mode`, `enable_decimal256`) and
/// unrecognized `Hint::Raw` hints default conservatively to `HintClass::Semantic`.
#[must_use]
pub fn classify_hint(hint: &Hint) -> HintClass {
    match hint {
        Hint::Leading(_) | Hint::Broadcast | Hint::Shuffle | Hint::UseMv(_) | Hint::NoUseMv(_) => {
            HintClass::ExecutionOnly
        }
        Hint::SetVar(kvs) => {
            let all_exec_only = !kvs.is_empty()
                && kvs.iter().all(|(k, _)| {
                    let key = k.value.to_ascii_lowercase();
                    EXECUTION_ONLY_SET_VAR_KEYS.contains(&key.as_str())
                });
            if all_exec_only {
                HintClass::ExecutionOnly
            } else {
                HintClass::Semantic
            }
        }
        Hint::Raw(_) => HintClass::Semantic,
    }
}
