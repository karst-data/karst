use std::path::PathBuf;

use karst_core::{
    build_dry_run_plan, build_dry_run_plan_with_plugins, inject_virtual_model, load_project,
    sha256_hex, LoadedModel, LoadedProject, MacroContext, MacroRegistry, ProjectConfig,
};
use karst_semantics::{CanonicalTableRef, CatalogSnapshot};
use karst_syntax::ast::FileItem;
use karst_syntax::parse_file;
use karst_wasm::{
    build_infinite_loop_plugin, build_static_abi_v1_plugin, build_substr_lint_plugin,
    GenerateRequest, MacroRequest, WasmError, WasmPlugin, WasmPluginCache, WasmPluginSet,
    ABI_VERSION, DEFAULT_FUEL,
};

#[test]
fn abi_v1_manifest_sha256_and_eval_macro_sql_validation() {
    let valid_bytes = build_static_abi_v1_plugin(
        ABI_VERSION,
        Some(r#"{"sql_fragment": "COALESCE(net_revenue, 0)"}"#),
        None,
        Some(r#"{"diagnostics": []}"#),
    );
    let plugin = WasmPlugin::from_bytes(valid_bytes.clone()).expect("valid ABI v1 plugin loads");
    assert_eq!(plugin.sha256(), sha256_hex(&valid_bytes));

    let manifest = plugin.manifest();
    assert_eq!(manifest.abi_version, 1);
    assert_eq!(manifest.hooks, vec!["eval_macro", "lint_plan"]);
    assert_eq!(manifest.initial_memory_pages, 1);

    let macro_resp = plugin
        .eval_macro(
            &MacroRequest {
                macro_name: "safe_coalesce".to_string(),
                args: vec!["net_revenue".to_string(), "0".to_string()],
                env: "dev".to_string(),
            },
            DEFAULT_FUEL,
        )
        .expect("eval_macro validates SQL fragment");
    assert_eq!(macro_resp.sql_fragment, "COALESCE(net_revenue, 0)");

    // Invalid SQL fragment must be rejected by host syntax guard
    let bad_bytes = build_static_abi_v1_plugin(
        ABI_VERSION,
        Some(r#"{"sql_fragment": "SELECT FROM ((("}"#),
        None,
        None,
    );
    let bad_plugin = WasmPlugin::from_bytes(bad_bytes).unwrap();
    let err = bad_plugin
        .eval_macro(
            &MacroRequest {
                macro_name: "broken".to_string(),
                args: Vec::new(),
                env: "dev".to_string(),
            },
            DEFAULT_FUEL,
        )
        .unwrap_err();
    assert!(matches!(err, WasmError::InvalidOutput(_)));
}

#[test]
fn generate_models_parses_and_validates_karst_model_sql() {
    let gen_json = r#"{
        "models": [{
            "virtual_path": "models/stg_users.sql",
            "sql": "MODEL (name lakehouse.silver.stg_users, kind FULL);\nSELECT user_id, email FROM lakehouse.bronze.users_raw;"
        }]
    }"#;
    let bytes = build_static_abi_v1_plugin(ABI_VERSION, None, Some(gen_json), None);
    let plugin = WasmPlugin::from_bytes(bytes).unwrap();

    let resp = plugin
        .generate_models(
            &GenerateRequest {
                project: "lakehouse".to_string(),
                env: "dev".to_string(),
                config_json: "{}".to_string(),
            },
            DEFAULT_FUEL,
        )
        .expect("generate_models succeeds");
    assert_eq!(resp.models.len(), 1);
    assert_eq!(resp.models[0].virtual_path, "models/stg_users.sql");
    assert!(resp.models[0].sql.contains("lakehouse.silver.stg_users"));
}

#[test]
fn lint_plan_scans_execution_plan_json_in_wasm_linear_memory() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).unwrap();
    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).unwrap();

    let matched_json = r#"{"diagnostics":[{"severity":"error","model":"orders_daily_mv","message":"MV found by WASM byte scanner"}]}"#;
    let ok_json = r#"{"diagnostics":[]}"#;

    // 1. Needle present in ExecutionPlan JSON -> returns error diagnostic
    let detect_bytes = build_substr_lint_plugin("orders_daily_mv", matched_json, ok_json);
    let detect_plugin = WasmPlugin::from_bytes(detect_bytes).unwrap();
    let res1 = detect_plugin.lint_plan(&plan, DEFAULT_FUEL).unwrap();
    assert_eq!(res1.diagnostics.len(), 1);
    assert_eq!(res1.diagnostics[0].severity, "error");
    assert_eq!(
        res1.diagnostics[0].model.as_deref(),
        Some("orders_daily_mv")
    );

    // 2. Needle absent in ExecutionPlan JSON -> scans entire buffer cleanly & returns empty diagnostics
    let absent_bytes = build_substr_lint_plugin("nonexistent_pii_table", matched_json, ok_json);
    let absent_plugin = WasmPlugin::from_bytes(absent_bytes).unwrap();
    let res2 = absent_plugin.lint_plan(&plan, DEFAULT_FUEL).unwrap();
    assert!(res2.diagnostics.is_empty());
}

#[test]
fn fuel_metering_terminates_infinite_loop_deterministically() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).unwrap();
    let ctx = MacroContext::default_for_env("dev", "");
    let plan = build_dry_run_plan(&project, "dev", &ctx).unwrap();

    let bytes = build_infinite_loop_plugin();
    let plugin = WasmPlugin::from_bytes(bytes).unwrap();
    let err = plugin.lint_plan(&plan, 500).unwrap_err();
    assert_eq!(err, WasmError::OutOfFuel);
}

#[test]
fn rejects_wrong_abi_version_and_invalid_wasm_magic() {
    let bad_magic = b"not a wasm binary".to_vec();
    let err1 = WasmPlugin::from_bytes(bad_magic).unwrap_err();
    assert!(matches!(err1, WasmError::InvalidBinary(_)));

    let wrong_abi = build_static_abi_v1_plugin(2, None, None, None);
    let err2 = WasmPlugin::from_bytes(wrong_abi).unwrap_err();
    assert_eq!(
        err2,
        WasmError::AbiMismatch {
            expected: 1,
            found: 2
        }
    );
}

#[test]
fn wasm_plugin_expands_macro_in_plan_and_invalidates_snapshot_hash() {
    let model_sql = r#"
MODEL (
  name lakehouse.gold.metrics,
  kind FULL
);
SELECT @custom_wasm_metric(10) AS metric_val;
"#;
    let parsed = parse_file(model_sql);
    assert!(parsed.diagnostics.is_empty());
    let FileItem::Model(def) = parsed.value.into_iter().next().unwrap() else {
        panic!("expected Model");
    };
    let project = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![LoadedModel {
            path: PathBuf::from("models/metrics.sql"),
            canonical_name: CanonicalTableRef {
                metalake: None,
                catalog: Some("lakehouse".to_string()),
                schema: Some("gold".to_string()),
                table: "metrics".to_string(),
            },
            def: *def,
            source: model_sql.to_string(),
        }],
        audits: Vec::new(),
        effective_vars: std::collections::BTreeMap::new(),
    };

    let p1 = WasmPlugin::from_bytes(build_static_abi_v1_plugin(
        ABI_VERSION,
        Some(r#"{"sql_fragment": "10 + 1"}"#),
        None,
        None,
    ))
    .unwrap();
    let p2 = WasmPlugin::from_bytes(build_static_abi_v1_plugin(
        ABI_VERSION,
        Some(r#"{"sql_fragment": "10 + 2"}"#),
        None,
        None,
    ))
    .unwrap();

    let ctx = MacroContext::default_for_env("dev", "");
    let set1 = WasmPluginSet::new(vec![p1]);
    let set2 = WasmPluginSet::new(vec![p2]);

    let plan1 = build_dry_run_plan_with_plugins(&project, "dev", &ctx, Some(&set1))
        .expect("plan1 with WASM macro succeeds");
    let plan2 = build_dry_run_plan_with_plugins(&project, "dev", &ctx, Some(&set2))
        .expect("plan2 with updated WASM macro succeeds");

    assert!(plan1.models[0]
        .expanded_sql
        .as_deref()
        .unwrap()
        .contains("10 + 1"));
    assert!(plan2.models[0]
        .expanded_sql
        .as_deref()
        .unwrap()
        .contains("10 + 2"));
    assert_ne!(
        plan1.models[0].fingerprints.data_hash,
        plan2.models[0].fingerprints.data_hash
    );
    assert_ne!(
        plan1.models[0].fingerprints.snapshot_id,
        plan2.models[0].fingerprints.snapshot_id
    );
}

#[test]
fn wasm_plugin_generate_models_injects_into_project_and_plans() {
    let gen_json = r#"{"models":[{"virtual_path":"virtual/generated_dim.sql","sql":"MODEL (name lakehouse.gold.generated_dim, kind FULL); SELECT 42 AS answer;"}]}"#;
    let plugin = WasmPlugin::from_bytes(build_static_abi_v1_plugin(
        ABI_VERSION,
        None,
        Some(gen_json),
        None,
    ))
    .unwrap();
    let set = WasmPluginSet::new(vec![plugin]);

    let lakehouse = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let mut project = load_project(&lakehouse).expect("lakehouse project loads");
    let generated = set
        .generate_all(&project.config.project_name, "dev", "{}")
        .expect("generate_all succeeds");
    assert_eq!(generated.len(), 1);

    inject_virtual_model(&mut project, &generated[0].virtual_path, &generated[0].sql)
        .expect("inject_virtual_model succeeds");

    let ctx = MacroContext::default_for_env("dev", "");
    let plan = build_dry_run_plan_with_plugins(&project, "dev", &ctx, Some(&set))
        .expect("plan with generated model succeeds");
    assert!(plan
        .models
        .iter()
        .any(|m| m.name == "prod_ml.lakehouse.gold.generated_dim"));
}

#[test]
fn wasm_plugin_cache_stores_reuses_and_detects_tampering() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let tmp = std::env::temp_dir().join(format!("karst_wasm_cache_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();

    let src_wasm = tmp.join("sample.wasm");
    let bytes = build_static_abi_v1_plugin(
        ABI_VERSION,
        Some(r#"{"sql_fragment": "COALESCE(x, 0)"}"#),
        None,
        None,
    );
    let expected_sha = sha256_hex(&bytes);
    std::fs::write(&src_wasm, &bytes).unwrap();

    let cache = WasmPluginCache::for_project_root(&tmp);
    let (p1, cached_path, hit1) = cache.load_or_cache_file(&src_wasm).unwrap();
    assert!(!hit1);
    assert_eq!(p1.sha256(), expected_sha);
    assert!(cached_path.exists());
    assert_eq!(
        cache.list_cached_hashes().unwrap(),
        vec![expected_sha.clone()]
    );

    let (p2, _, hit2) = cache.load_or_cache_file(&src_wasm).unwrap();
    assert!(hit2);
    assert_eq!(p2.sha256(), expected_sha);

    let loaded_by_sha = cache.load_by_sha256(&expected_sha).unwrap().unwrap();
    assert_eq!(loaded_by_sha.sha256(), expected_sha);

    // Tamper with cached artifact -> load_by_sha256 and load_or_cache_file reject hash mismatch
    std::fs::write(&cached_path, b"corrupted wasm bytes").unwrap();
    let err_sha = cache.load_by_sha256(&expected_sha).unwrap_err();
    assert!(matches!(err_sha, WasmError::InvalidBinary(_)));
    let err_file = cache.load_or_cache_file(&src_wasm).unwrap_err();
    assert!(matches!(err_file, WasmError::InvalidBinary(_)));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn real_rust_wasm32_plugin_compiles_and_executes_all_abi_v1_hooks() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let tmp =
        std::env::temp_dir().join(format!("karst_wasm32_real_{}_{nanos}", std::process::id()));
    let plugin_copy = tmp.join("plugin");
    std::fs::create_dir_all(plugin_copy.join("src")).unwrap();

    let plugin_src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/plugins/karst_sample_plugin");
    std::fs::copy(
        plugin_src_dir.join("Cargo.toml"),
        plugin_copy.join("Cargo.toml"),
    )
    .unwrap();
    std::fs::copy(
        plugin_src_dir.join("src/lib.rs"),
        plugin_copy.join("src/lib.rs"),
    )
    .unwrap();

    let target_dir = tmp.join("target");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let output = std::process::Command::new(cargo)
        .args([
            "build",
            "--manifest-path",
            plugin_copy.join("Cargo.toml").to_str().unwrap(),
            "--target",
            "wasm32-unknown-unknown",
            "--release",
            "--target-dir",
            target_dir.to_str().unwrap(),
        ])
        .output()
        .expect("invoke cargo for wasm32-unknown-unknown");
    assert!(
        output.status.success(),
        "wasm32 build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let built_wasm = target_dir.join("wasm32-unknown-unknown/release/karst_sample_plugin.wasm");
    let cache = WasmPluginCache::for_project_root(&tmp);
    let (plugin, _, hit) = cache.load_or_cache_file(&built_wasm).unwrap();
    assert!(!hit);
    let sha = plugin.sha256().to_string();

    let manifest = plugin.manifest();
    assert_eq!(manifest.abi_version, ABI_VERSION);
    assert_eq!(
        manifest.hooks,
        vec!["eval_macro", "generate_models", "lint_plan"]
    );

    // 1. eval_macro via real wasm32-unknown-unknown guest (includes f64 formatting)
    let macro_resp = plugin
        .eval_macro(
            &MacroRequest {
                macro_name: "safe_pct".to_string(),
                args: vec!["revenue".to_string(), "clicks".to_string()],
                env: "prod".to_string(),
            },
            DEFAULT_FUEL,
        )
        .expect("real wasm32 eval_macro");
    assert!(
        macro_resp.sql_fragment.contains("revenue")
            && macro_resp.sql_fragment.contains("clicks")
            && macro_resp.sql_fragment.contains("100.0"),
        "unexpected sql_fragment: {}",
        macro_resp.sql_fragment
    );

    // 2. generate_models + inject_virtual_model + plan
    let lakehouse = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let mut project = load_project(&lakehouse).unwrap();
    let gen_resp = plugin
        .generate_models(
            &GenerateRequest {
                project: project.config.project_name.clone(),
                env: "prod".to_string(),
                config_json: "{}".to_string(),
            },
            DEFAULT_FUEL,
        )
        .expect("real wasm32 generate_models");
    assert_eq!(gen_resp.models.len(), 1);
    assert!(gen_resp.models[0].sql.contains("plugin_health_prod"));
    inject_virtual_model(
        &mut project,
        &gen_resp.models[0].virtual_path,
        &gen_resp.models[0].sql,
    )
    .unwrap();

    // 3. lint_plan on ExecutionPlan JSON
    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan_with_plugins(&project, "prod", &ctx, None).unwrap();
    assert!(plan
        .models
        .iter()
        .any(|m| m.name == "prod_ml.lakehouse.gold.plugin_health_prod"));
    let lint_resp = plugin.lint_plan(&plan, DEFAULT_FUEL).unwrap();
    assert_eq!(lint_resp.diagnostics.len(), 1);
    assert_eq!(
        lint_resp.diagnostics[0].model.as_deref(),
        Some("orders_daily_mv")
    );

    // 4. Reload from .karst-cache/wasm/<sha256>.wasm
    assert!(cache.load_by_sha256(&sha).unwrap().is_some());

    let _ = std::fs::remove_dir_all(&tmp);
}
