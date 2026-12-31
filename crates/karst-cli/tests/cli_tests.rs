use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use karst_catalog_gravitino::{parse_json, JsonValue};
use karst_lsp::protocol::read_lsp_message;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), id));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn karst_bin() -> &'static str {
    env!("CARGO_BIN_EXE_karst")
}

fn run_karst(args: &[&str]) -> Output {
    Command::new(karst_bin())
        .args(args)
        .output()
        .expect("spawn karst binary")
}

fn lakehouse_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse")
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn frame_lsp(msg: &str) -> String {
    format!("Content-Length: {}\r\n\r\n{}", msg.len(), msg)
}

#[test]
fn cli_init_dag_plan_render_apply_status_gc_round_trip() {
    let tmp = TempDir::new("karst_cli_e2e_init");
    let proj_dir = tmp.path().join("demo_proj");
    let state_db = tmp.path().join("state.db");

    let proj = proj_dir.to_str().unwrap();
    let db = state_db.to_str().unwrap();

    // 1. init succeeds first time, refuses overwrite second time
    let out = run_karst(&["init", proj]);
    assert!(out.status.success(), "init stderr: {}", stderr_str(&out));
    assert!(stdout_str(&out).contains("Initialized karst project"));

    let out_again = run_karst(&["init", proj]);
    assert!(
        !out_again.status.success(),
        "second init should refuse overwrite"
    );

    // 2. dag --dot and dag --json
    let out = run_karst(&["dag", proj, "--dot"]);
    assert!(
        out.status.success(),
        "dag --dot stderr: {}",
        stderr_str(&out)
    );
    let dot = stdout_str(&out);
    assert!(dot.contains("digraph"));
    assert!(dot.contains("country_codes"));

    let out = run_karst(&["dag", proj, "--json"]);
    assert!(
        out.status.success(),
        "dag --json stderr: {}",
        stderr_str(&out)
    );
    let dag_json = parse_json(&stdout_str(&out)).expect("valid dag JSON");
    assert!(dag_json.get("topo_order").is_some());
    assert!(dag_json.get("nodes").is_some());

    // 3. plan (human summary) and plan --json
    let out = run_karst(&["plan", proj]);
    assert!(out.status.success(), "plan stderr: {}", stderr_str(&out));
    let plan_txt = stdout_str(&out);
    assert!(
        plan_txt.contains("country_name"),
        "expected seed column in plan summary:\n{plan_txt}"
    );
    assert!(
        plan_txt.contains("LOAD_SEED"),
        "expected LOAD_SEED step in plan summary:\n{plan_txt}"
    );

    let out = run_karst(&["plan", proj, "--json"]);
    assert!(
        out.status.success(),
        "plan --json stderr: {}",
        stderr_str(&out)
    );
    let plan_json = parse_json(&stdout_str(&out)).expect("valid plan JSON");
    assert_eq!(
        plan_json.get("env").and_then(JsonValue::as_str),
        Some("dev")
    );

    // 4. render
    let out = run_karst(&["render", proj]);
    assert!(out.status.success(), "render stderr: {}", stderr_str(&out));
    let rendered = stdout_str(&out);
    assert!(rendered.contains("INSERT OVERWRITE"));
    assert!(rendered.contains("United States"));

    // 5. apply --dry-run populates SQLite state store
    let out = run_karst(&["apply", proj, "--state", db, "--dry-run"]);
    assert!(out.status.success(), "apply stderr: {}", stderr_str(&out));

    // 6. status reflects epoch 1 and both models
    let out = run_karst(&["status", "--state", db, "--env", "dev"]);
    assert!(out.status.success(), "status stderr: {}", stderr_str(&out));
    let status_txt = stdout_str(&out);
    assert!(
        status_txt.contains("Environment `dev` (epoch=1"),
        "unexpected status output:\n{status_txt}"
    );
    assert!(status_txt.contains("country_codes"));
    assert!(status_txt.contains("orders"));

    // 7. plan against state shows no_change
    let out = run_karst(&["plan", proj, "--state", db]);
    assert!(
        out.status.success(),
        "plan --state stderr: {}",
        stderr_str(&out)
    );
    let diff_txt = stdout_str(&out);
    assert!(diff_txt.contains("State Diff vs `dev`"));
    assert!(diff_txt.contains("no_change"));

    // 8. gc --dry-run returns valid JSON with status=ok
    let out = run_karst(&["gc", "--state", db, "--keep-recent", "1", "--dry-run"]);
    assert!(out.status.success(), "gc stderr: {}", stderr_str(&out));
    let gc_json = parse_json(&stdout_str(&out)).expect("valid gc JSON");
    assert_eq!(
        gc_json.get("status").and_then(JsonValue::as_str),
        Some("ok")
    );
}

#[test]
fn cli_lakehouse_parse_fmt_deps_check_lineage_test_and_drift() {
    let lh = lakehouse_dir();
    let lh_str = lh.to_str().unwrap();
    let silver_path = lh.join("models/silver_orders.sql");
    let silver = silver_path.to_str().unwrap();

    // 1. parse / fmt / deps / check on silver_orders.sql
    let out = run_karst(&["parse", silver]);
    assert!(out.status.success(), "parse stderr: {}", stderr_str(&out));
    assert!(stdout_str(&out).contains("Parsed 1 item(s)"));

    let out = run_karst(&["fmt", silver]);
    assert!(out.status.success(), "fmt stderr: {}", stderr_str(&out));
    let formatted = stdout_str(&out);
    assert!(formatted.contains("MODEL ("));
    assert!(formatted.contains("SELECT"));

    let out = run_karst(&["deps", silver]);
    assert!(out.status.success(), "deps stderr: {}", stderr_str(&out));
    assert!(stdout_str(&out).contains("orders_raw"));

    let out = run_karst(&["check", silver]);
    assert!(out.status.success(), "check stderr: {}", stderr_str(&out));
    let check_txt = stdout_str(&out);
    assert!(check_txt.contains("ok:"));
    assert!(check_txt.contains("normalized_hash_preview"));

    // 2. lineage across lakehouse project
    let out = run_karst(&["lineage", lh_str, "orders_daily_mv.total_avg_price"]);
    assert!(out.status.success(), "lineage stderr: {}", stderr_str(&out));
    let lin_txt = stdout_str(&out);
    assert!(lin_txt.contains("Lineage for"));
    assert!(lin_txt.contains("total_avg_price"));
    assert!(lin_txt.contains("net_revenue"));

    // 3. test --render-only
    let out = run_karst(&["test", lh_str, "--render-only"]);
    assert!(out.status.success(), "test stderr: {}", stderr_str(&out));
    assert!(stdout_str(&out).contains("-- TEST:"));

    // 4. drift detection (NO_DRIFT, ONLINE_ALTER, IMMUTABLE_REBUILD)
    let tmp = TempDir::new("karst_cli_e2e_drift");
    let proj_dir = tmp.path().join("drift_proj");
    let proj = proj_dir.to_str().unwrap();
    let out = run_karst(&["init", proj]);
    assert!(out.status.success(), "init stderr: {}", stderr_str(&out));

    // Add a standalone indexed model so missing index exercises ONLINE_ALTER cleanly.
    fs::write(
        proj_dir.join("models/indexed_events.sql"),
        r#"MODEL (
  name lakehouse.raw.indexed_events,
  kind FULL,
  storage DORIS (
    key DUPLICATE (event_id),
    distributed_by HASH(event_id) BUCKETS 4,
    indexes (INDEX idx_kind (event_kind) USING INVERTED)
  )
);

SELECT order_id AS event_id, country_code AS event_kind
FROM lakehouse.bronze.orders_raw;
"#,
    )
    .expect("write indexed_events model");

    let ddl_match = tmp.path().join("ddl_match.sql");
    fs::write(
        &ddl_match,
        "CREATE TABLE prod_ml.lakehouse.raw.country_codes (\n\
           code STRING,\n\
           country_name STRING\n\
         )\n\
         DUPLICATE KEY(code)\n\
         DISTRIBUTED BY HASH(code) BUCKETS 4;\n",
    )
    .unwrap();
    let out = run_karst(&[
        "drift",
        proj,
        "--model",
        "country_codes",
        "--live-ddl",
        ddl_match.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "drift NO_DRIFT stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("NO_DRIFT"));

    let ddl_missing_idx = tmp.path().join("ddl_missing_idx.sql");
    fs::write(
        &ddl_missing_idx,
        "CREATE TABLE prod_ml.lakehouse.raw.indexed_events (\n\
           event_id BIGINT,\n\
           event_kind STRING\n\
         )\n\
         DUPLICATE KEY(event_id)\n\
         DISTRIBUTED BY HASH(event_id) BUCKETS 4;\n",
    )
    .unwrap();
    let out = run_karst(&[
        "drift",
        proj,
        "--model",
        "indexed_events",
        "--live-ddl",
        ddl_missing_idx.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "drift ONLINE_ALTER stderr: {}",
        stderr_str(&out)
    );
    let alter_out = stdout_str(&out);
    assert!(alter_out.contains("ONLINE_ALTER"));
    assert!(alter_out.contains("ADD INDEX idx_kind"));

    let ddl_buckets = tmp.path().join("ddl_buckets.sql");
    fs::write(
        &ddl_buckets,
        "CREATE TABLE prod_ml.lakehouse.raw.country_codes (\n\
           code STRING,\n\
           country_name STRING\n\
         )\n\
         DUPLICATE KEY(code)\n\
         DISTRIBUTED BY HASH(code) BUCKETS 16;\n",
    )
    .unwrap();
    let out = run_karst(&[
        "drift",
        proj,
        "--model",
        "country_codes",
        "--live-ddl",
        ddl_buckets.to_str().unwrap(),
    ]);
    assert!(
        !out.status.success(),
        "drift IMMUTABLE_REBUILD should exit non-zero"
    );
    assert!(stdout_str(&out).contains("IMMUTABLE_REBUILD"));
}

#[test]
fn cli_export_steps_exec_step_and_cancel_step() {
    let lh = lakehouse_dir();
    let lh_str = lh.to_str().unwrap();

    let out = run_karst(&[
        "export-steps",
        lh_str,
        "--workflow-id",
        "wf-e2e",
        "--task-queue",
        "q-e2e",
    ]);
    assert!(
        out.status.success(),
        "export-steps stderr: {}",
        stderr_str(&out)
    );
    let raw_steps = stdout_str(&out);
    let parsed = parse_json(&raw_steps).expect("export-steps stdout must be valid JSON");
    let JsonValue::Array(items) = parsed else {
        panic!("expected JSON array from export-steps, got: {raw_steps}");
    };
    assert!(!items.is_empty(), "expected non-empty step array");

    let first_obj_line = raw_steps
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with('{'))
        .expect("at least one JSON object line")
        .trim_end_matches(',');
    assert!(first_obj_line.contains("\"wf-e2e\""));
    assert!(first_obj_line.contains("\"q-e2e\""));

    let tmp = TempDir::new("karst_cli_e2e_steps");
    let payload_path = tmp.path().join("step.json");
    fs::write(&payload_path, first_obj_line).unwrap();

    let out = run_karst(&[
        "exec-step",
        "--payload",
        payload_path.to_str().unwrap(),
        "--dry-run",
    ]);
    assert!(
        out.status.success(),
        "exec-step stderr: {}",
        stderr_str(&out)
    );
    let exec_json = parse_json(&stdout_str(&out)).expect("exec-step output must be valid JSON");
    assert_eq!(
        exec_json.get("status").and_then(JsonValue::as_str),
        Some("ok")
    );

    let out = run_karst(&["cancel-step", "--connection-id", "42", "--dry-run"]);
    assert!(
        out.status.success(),
        "cancel-step stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("Cancelled query connection 42 (dry-run)"));
}

#[test]
fn cli_transpile_and_wasm_plugin_pipeline() {
    let tmp = TempDir::new("karst_cli_e2e_transpile_wasm");
    let pg_sql = tmp.path().join("pg_query.sql");
    fs::write(
        &pg_sql,
        "SELECT user_id::BIGINT, name FROM users WHERE name ILIKE '%abc%' AND DATE_TRUNC('day', created_at) >= '2026-01-01';\n",
    )
    .unwrap();

    let out = run_karst(&[
        "transpile",
        pg_sql.to_str().unwrap(),
        "--from",
        "postgres",
        "--explain",
    ]);
    assert!(
        out.status.success(),
        "transpile stderr: {}",
        stderr_str(&out)
    );
    let transpiled = stdout_str(&out);
    assert!(
        transpiled.contains("CAST(") && transpiled.contains("AS BIGINT"),
        "expected CAST rewrite in transpiled SQL:\n{transpiled}"
    );
    assert!(stderr_str(&out).contains("-- Rewrite notes"));

    let wasm_path = tmp.path().join("sample.wasm");
    let wasm = wasm_path.to_str().unwrap();

    let out = run_karst(&["plugin", "init-sample", "--out", wasm]);
    assert!(
        out.status.success(),
        "plugin init-sample stderr: {}",
        stderr_str(&out)
    );
    assert!(fs::metadata(&wasm_path).unwrap().len() > 0);

    let out = run_karst(&["plugin", "inspect", wasm]);
    assert!(
        out.status.success(),
        "plugin inspect stderr: {}",
        stderr_str(&out)
    );
    let inspect_txt = stdout_str(&out);
    assert!(inspect_txt.contains("abi_version: 1"));
    assert!(inspect_txt.contains("sha256:"));

    let out = run_karst(&["plugin", "eval-macro", wasm, "--macro", "my_macro"]);
    assert!(
        out.status.success(),
        "plugin eval-macro stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("COALESCE(amount, 0)"));

    let lh = lakehouse_dir();
    let out = run_karst(&["plan", lh.to_str().unwrap(), "--plugin", wasm]);
    assert!(
        out.status.success(),
        "plan --plugin stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("[WARNING] orders_daily_mv: sample WASM lint advisory"));
}

#[test]
fn cli_lsp_stdio_initialize_diagnostics_and_shutdown() {
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stream = [
            frame_lsp(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":"file:///tmp/e2e_lsp.sql","languageId":"sql","version":1,"text":"SELECT FROM;"}}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","id":2,"method":"shutdown","params":null}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ]
        .concat();
        stdin.write_all(stream.as_bytes()).expect("write lsp stdin");
        stdin.flush().expect("flush lsp stdin");
    }

    let output = child.wait_with_output().expect("wait karst lsp");
    assert!(
        output.status.success(),
        "karst lsp stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut reader = std::io::BufReader::new(std::io::Cursor::new(output.stdout));
    let mut msgs = Vec::new();
    while let Some(raw) = read_lsp_message(&mut reader).expect("read framed lsp response") {
        msgs.push(parse_json(&raw).expect("parse lsp response json"));
    }

    let init_resp = msgs
        .iter()
        .find(|m| m.get("id").and_then(JsonValue::as_i64) == Some(1))
        .expect("initialize response");
    assert_eq!(
        init_resp
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("hoverProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    let diag_notif = msgs
        .iter()
        .find(|m| {
            m.get("method").and_then(JsonValue::as_str) == Some("textDocument/publishDiagnostics")
        })
        .expect("publishDiagnostics notification");
    let diags = diag_notif
        .get("params")
        .and_then(|p| p.get("diagnostics"))
        .and_then(JsonValue::as_array)
        .expect("diagnostics array");
    assert!(
        !diags.is_empty(),
        "expected parse diagnostics for broken SQL"
    );

    assert!(
        msgs.iter()
            .any(|m| m.get("id").and_then(JsonValue::as_i64) == Some(2)),
        "expected shutdown response with id=2"
    );
}

#[test]
fn cli_envs_history_rollback_and_expire_ttl_lifecycle() {
    let tmp = TempDir::new("karst_cli_e2e_lifecycle");
    let proj_dir = tmp.path().join("lifecycle_proj");
    let state_db = tmp.path().join("state.db");
    let proj = proj_dir.to_str().unwrap();
    let db = state_db.to_str().unwrap();

    let out = run_karst(&["init", proj]);
    assert!(out.status.success(), "init stderr: {}", stderr_str(&out));

    // Apply v1 to ephemeral env `pr_42` with a 3600s TTL
    let out = run_karst(&[
        "apply",
        proj,
        "--env",
        "pr_42",
        "--state",
        db,
        "--ttl",
        "3600",
        "--dry-run",
    ]);
    assert!(
        out.status.success(),
        "apply v1 stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("env_epoch=1"));

    let extract_orders_snap = |status_text: &str| -> String {
        status_text
            .lines()
            .find(|l| l.contains("orders") && l.contains("snapshot="))
            .expect("orders binding line in status")
            .split("snapshot=")
            .nth(1)
            .unwrap()
            .split("..")
            .next()
            .unwrap()
            .to_string()
    };

    let out = run_karst(&["status", "--state", db, "--env", "pr_42"]);
    assert!(
        out.status.success(),
        "status v1 stderr: {}",
        stderr_str(&out)
    );
    let snap_v1 = extract_orders_snap(&stdout_str(&out));

    // Mutate models/orders.sql to add `'v2' AS rev`
    let orders_path = proj_dir.join("models/orders.sql");
    let orig_orders = fs::read_to_string(&orders_path).unwrap();
    let updated_orders = orig_orders.replace(
        "@safe_div(o.net_revenue, o.item_count) AS avg_item_price",
        "@safe_div(o.net_revenue, o.item_count) AS avg_item_price,\n  'v2' AS rev",
    );
    assert_ne!(orig_orders, updated_orders);
    fs::write(&orders_path, updated_orders).unwrap();

    // Apply v2 -> epoch 2 with distinct orders snapshot
    let out = run_karst(&[
        "apply",
        proj,
        "--env",
        "pr_42",
        "--state",
        db,
        "--ttl",
        "3600",
        "--dry-run",
    ]);
    assert!(
        out.status.success(),
        "apply v2 stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("env_epoch=2"));

    let out = run_karst(&["status", "--state", db, "--env", "pr_42"]);
    assert!(
        out.status.success(),
        "status v2 stderr: {}",
        stderr_str(&out)
    );
    let status_v2 = stdout_str(&out);
    assert!(status_v2.contains("Environment `pr_42` (epoch=2"));
    let snap_v2 = extract_orders_snap(&status_v2);
    assert_ne!(snap_v1, snap_v2);

    // `envs` lists `pr_42` at epoch=2 with non-never expiration
    let out = run_karst(&["envs", "--state", db]);
    assert!(out.status.success(), "envs stderr: {}", stderr_str(&out));
    let envs_txt = stdout_str(&out);
    assert!(envs_txt.contains("pr_42"));
    assert!(envs_txt.contains("epoch=2"));
    assert!(!envs_txt.contains("expires_at=never"));

    // `history` lists both applied plans
    let out = run_karst(&["history", "--state", db, "--env", "pr_42"]);
    assert!(out.status.success(), "history stderr: {}", stderr_str(&out));
    let hist_txt = stdout_str(&out);
    let applied_plan_lines = hist_txt
        .lines()
        .filter(|l| l.contains("plan_") && l.contains("status=applied"))
        .count();
    assert_eq!(applied_plan_lines, 2, "unexpected history:\n{hist_txt}");

    // `rollback` reverts `pr_42` to v1 and bumps env_epoch to 3
    let out = run_karst(&["rollback", "--state", db, "--env", "pr_42", "--dry-run"]);
    assert!(
        out.status.success(),
        "rollback stderr: {}",
        stderr_str(&out)
    );
    let rb_txt = stdout_str(&out);
    assert!(rb_txt.contains("Rolled back `pr_42`"));
    assert!(rb_txt.contains("env_epoch=3"));

    let out = run_karst(&["status", "--state", db, "--env", "pr_42"]);
    assert!(
        out.status.success(),
        "status after rollback stderr: {}",
        stderr_str(&out)
    );
    let status_v3 = stdout_str(&out);
    assert!(status_v3.contains("epoch=3"));
    assert_eq!(extract_orders_snap(&status_v3), snap_v1);

    // `expire-env` marks `pr_42` expired, and `gc --keep-recent 0 --dry-run` succeeds
    let out = run_karst(&["expire-env", "--state", db, "--env", "pr_42"]);
    assert!(
        out.status.success(),
        "expire-env stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("Expired environment `pr_42`"));

    let out = run_karst(&["gc", "--state", db, "--keep-recent", "0", "--dry-run"]);
    assert!(out.status.success(), "gc stderr: {}", stderr_str(&out));
    let gc_json = parse_json(&stdout_str(&out)).expect("valid gc JSON");
    assert_eq!(
        gc_json.get("status").and_then(JsonValue::as_str),
        Some("ok")
    );
}

#[test]
fn cli_incremental_state_aware_plan_apply_skip_and_restate() {
    let tmp = TempDir::new("karst_cli_e2e_incremental");
    let state_db = tmp.path().join("state.db");
    let db = state_db.to_str().unwrap();
    let lh = lakehouse_dir();
    let lh_str = lh.to_str().unwrap();
    let events_fqn = "prod_ml.lakehouse.analytics.events";

    let event_batches_from_json = |raw: &str| -> Vec<(String, String)> {
        let parsed = parse_json(raw).expect("valid plan JSON");
        parsed
            .get("steps")
            .and_then(JsonValue::as_array)
            .expect("steps array")
            .iter()
            .filter(|s| {
                s.get("type").and_then(JsonValue::as_str) == Some("RunIntervalBatch")
                    && s.get("model").and_then(JsonValue::as_str) == Some(events_fqn)
            })
            .map(|s| {
                (
                    s.get("start_ts")
                        .and_then(JsonValue::as_str)
                        .unwrap()
                        .to_string(),
                    s.get("end_ts")
                        .and_then(JsonValue::as_str)
                        .unwrap()
                        .to_string(),
                )
            })
            .collect()
    };

    // 1. Apply 2 hours [00:00, 02:00) on `dev`
    let out = run_karst(&[
        "apply",
        lh_str,
        "--env",
        "dev",
        "--state",
        db,
        "--start",
        "2026-10-30 00:00:00",
        "--end",
        "2026-10-30 02:00:00",
        "--dry-run",
    ]);
    assert!(
        out.status.success(),
        "apply 2h stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("env_epoch=1"));

    // 2. Plan extended 3-hour window [00:00, 03:00) -> only 1 missing hour [02:00, 03:00)
    let out = run_karst(&[
        "plan",
        lh_str,
        "--env",
        "dev",
        "--state",
        db,
        "--start",
        "2026-10-30 00:00:00",
        "--end",
        "2026-10-30 03:00:00",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "plan extended stderr: {}",
        stderr_str(&out)
    );
    let ext_batches = event_batches_from_json(&stdout_str(&out));
    assert_eq!(
        ext_batches,
        vec![(
            "2026-10-30 02:00:00".to_string(),
            "2026-10-30 03:00:00".to_string()
        )]
    );

    // 3. Plan already-filled window [00:00, 02:00) -> 0 batches
    let out = run_karst(&[
        "plan",
        lh_str,
        "--env",
        "dev",
        "--state",
        db,
        "--start",
        "2026-10-30 00:00:00",
        "--end",
        "2026-10-30 02:00:00",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "plan filled stderr: {}",
        stderr_str(&out)
    );
    assert!(event_batches_from_json(&stdout_str(&out)).is_empty());

    // 4. Plan with --restate on [00:00, 02:00) -> 2 hourly batches
    let out = run_karst(&[
        "plan",
        lh_str,
        "--env",
        "dev",
        "--state",
        db,
        "--start",
        "2026-10-30 00:00:00",
        "--end",
        "2026-10-30 02:00:00",
        "--restate",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "plan restate stderr: {}",
        stderr_str(&out)
    );
    assert_eq!(event_batches_from_json(&stdout_str(&out)).len(), 2);
}

#[test]
fn cli_select_subgraph_and_state_aware_export_steps_epoch_fencing() {
    let tmp = TempDir::new("karst_cli_e2e_select_fencing");
    let state_db = tmp.path().join("state.db");
    let db = state_db.to_str().unwrap();
    let lh = lakehouse_dir();
    let lh_str = lh.to_str().unwrap();

    // 1. `dag --select orders_daily_mv --json` returns 1 node
    let out = run_karst(&["dag", lh_str, "--select", "orders_daily_mv", "--json"]);
    assert!(
        out.status.success(),
        "dag --select stderr: {}",
        stderr_str(&out)
    );
    let dag_one = parse_json(&stdout_str(&out)).expect("dag single JSON");
    assert_eq!(
        dag_one
            .get("nodes")
            .and_then(JsonValue::as_array)
            .map(<[_]>::len),
        Some(1)
    );

    // 2. `dag --select +orders_daily_mv --json` returns 2 nodes (silver.orders + orders_daily_mv)
    let out = run_karst(&["dag", lh_str, "--select", "+orders_daily_mv", "--json"]);
    assert!(
        out.status.success(),
        "dag --select +stderr: {}",
        stderr_str(&out)
    );
    let dag_up = parse_json(&stdout_str(&out)).expect("dag upstream JSON");
    assert_eq!(
        dag_up
            .get("nodes")
            .and_then(JsonValue::as_array)
            .map(<[_]>::len),
        Some(2)
    );

    // 3. Full apply -> epoch 1, then partial `--select orders_daily_mv` apply -> epoch 2 preserving all 3 models
    let out = run_karst(&["apply", lh_str, "--env", "dev", "--state", db, "--dry-run"]);
    assert!(
        out.status.success(),
        "full apply stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("env_epoch=1"));

    let out = run_karst(&[
        "apply",
        lh_str,
        "--env",
        "dev",
        "--state",
        db,
        "--select",
        "orders_daily_mv",
        "--dry-run",
    ]);
    assert!(
        out.status.success(),
        "partial apply stderr: {}",
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("env_epoch=2"));

    let out = run_karst(&["status", "--state", db, "--env", "dev"]);
    assert!(out.status.success(), "status stderr: {}", stderr_str(&out));
    let status_txt = stdout_str(&out);
    assert!(status_txt.contains("orders_daily_mv"));
    assert!(status_txt.contains("silver.orders"));
    assert!(status_txt.contains("analytics.events"));

    // 4. State-aware `export-steps` stamps `expected_env_epoch = 2` and filters subgraph `silver.orders+`
    let out = run_karst(&[
        "export-steps",
        lh_str,
        "--env",
        "dev",
        "--state",
        db,
        "--select",
        "silver.orders+",
        "--start",
        "2026-10-30 00:00:00",
        "--end",
        "2026-10-30 02:00:00",
    ]);
    assert!(
        out.status.success(),
        "export-steps stderr: {}",
        stderr_str(&out)
    );
    let steps_raw = stdout_str(&out);
    let steps_json = parse_json(&steps_raw).expect("export-steps JSON array");
    let JsonValue::Array(items) = steps_json else {
        panic!("expected array from export-steps");
    };
    assert!(!items.is_empty());
    for item in &items {
        assert_eq!(
            item.get("expected_env_epoch").and_then(JsonValue::as_i64),
            Some(2)
        );
        assert_ne!(
            item.get("model").and_then(JsonValue::as_str),
            Some("prod_ml.lakehouse.analytics.events")
        );
    }

    // 5. Stale `PromoteEnvironment` payload fails deterministically with `non_retryable` epoch mismatch
    let promote_line = steps_raw
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with('{') && l.contains("\"step_kind\":\"PromoteEnvironment\""))
        .expect("PromoteEnvironment step line")
        .trim_end_matches(',');
    assert!(promote_line.contains("\"expected_env_epoch\":2"));
    let stale_payload =
        promote_line.replace("\"expected_env_epoch\":2", "\"expected_env_epoch\":0");

    let stale_path = tmp.path().join("stale_promote.json");
    fs::write(&stale_path, stale_payload).unwrap();

    let out = run_karst(&[
        "exec-step",
        "--payload",
        stale_path.to_str().unwrap(),
        "--state",
        db,
        "--dry-run",
    ]);
    assert!(
        !out.status.success(),
        "stale PromoteEnvironment must fail epoch fencing"
    );
    let stale_resp = parse_json(&stdout_str(&out)).expect("stale exec-step JSON response");
    assert_eq!(
        stale_resp.get("status").and_then(JsonValue::as_str),
        Some("non_retryable")
    );
    assert!(stale_resp
        .get("error")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .contains("epoch mismatch"));
}

#[test]
fn cli_live_ddl_dir_auto_plans_renders_and_exports_online_alters() {
    let tmp = TempDir::new("karst_cli_e2e_live_ddl_dir");
    let proj_dir = tmp.path().join("alter_proj");
    let ddl_dir = tmp.path().join("live_ddls");
    let state_db = tmp.path().join("state.db");
    fs::create_dir_all(&ddl_dir).unwrap();

    let proj = proj_dir.to_str().unwrap();
    let ddls = ddl_dir.to_str().unwrap();
    let db = state_db.to_str().unwrap();

    let out = run_karst(&["init", proj]);
    assert!(out.status.success(), "init stderr: {}", stderr_str(&out));

    fs::write(
        proj_dir.join("models/indexed_events.sql"),
        r#"MODEL (
  name lakehouse.raw.indexed_events,
  kind FULL,
  storage DORIS (
    key DUPLICATE (event_id),
    distributed_by HASH(event_id) BUCKETS 4,
    indexes (INDEX idx_kind (event_kind) USING INVERTED)
  )
);

SELECT order_id AS event_id, country_code AS event_kind
FROM lakehouse.bronze.orders_raw;
"#,
    )
    .unwrap();

    fs::write(
        ddl_dir.join("indexed_events.sql"),
        "CREATE TABLE prod_ml.lakehouse.raw.indexed_events (\n\
           event_id BIGINT,\n\
           event_kind STRING\n\
         )\n\
         DUPLICATE KEY(event_id)\n\
         DISTRIBUTED BY HASH(event_id) BUCKETS 4;\n",
    )
    .unwrap();

    // 1. `plan --live-ddl-dir` emits AlterPhysicalTable step
    let out = run_karst(&["plan", proj, "--live-ddl-dir", ddls, "--json"]);
    assert!(out.status.success(), "plan stderr: {}", stderr_str(&out));
    let plan_json = parse_json(&stdout_str(&out)).expect("plan JSON");
    let alter_step = plan_json
        .get("steps")
        .and_then(JsonValue::as_array)
        .expect("steps array")
        .iter()
        .find(|s| s.get("type").and_then(JsonValue::as_str) == Some("AlterPhysicalTable"))
        .expect("AlterPhysicalTable step");
    assert!(alter_step
        .get("alter_sql")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .contains("ADD INDEX idx_kind"));

    // 2. `render --live-ddl-dir` renders ALTER TABLE statement
    let out = run_karst(&["render", proj, "--live-ddl-dir", ddls]);
    assert!(out.status.success(), "render stderr: {}", stderr_str(&out));
    let rendered = stdout_str(&out);
    assert!(rendered.contains("ALTER TABLE"));
    assert!(rendered.contains("ADD INDEX idx_kind"));

    // 3. `export-steps --live-ddl-dir` exports Temporal AlterPhysicalTable payload
    let out = run_karst(&["export-steps", proj, "--live-ddl-dir", ddls]);
    assert!(
        out.status.success(),
        "export-steps stderr: {}",
        stderr_str(&out)
    );
    let steps_json = parse_json(&stdout_str(&out)).expect("export-steps JSON array");
    let JsonValue::Array(steps) = steps_json else {
        panic!("expected JSON array from export-steps");
    };
    assert!(steps.iter().any(|s| {
        s.get("step_kind").and_then(JsonValue::as_str) == Some("AlterPhysicalTable")
            && s.get("sql")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .contains("ADD INDEX idx_kind")
    }));

    // 4. `apply --live-ddl-dir --dry-run` succeeds cleanly
    let out = run_karst(&[
        "apply",
        proj,
        "--state",
        db,
        "--live-ddl-dir",
        ddls,
        "--dry-run",
    ]);
    assert!(out.status.success(), "apply stderr: {}", stderr_str(&out));
    assert!(stdout_str(&out).contains("env_epoch=1"));
}

#[test]
fn cli_temporal_export_steps_to_exec_step_full_workflow_promotes_state() {
    let tmp = TempDir::new("karst_cli_e2e_temporal_full");
    let state_db = tmp.path().join("fresh.db");
    let db = state_db.to_str().unwrap();
    let lh = lakehouse_dir();
    let lh_str = lh.to_str().unwrap();

    // 1. Export all Temporal steps for `prod` against a fresh state store
    let out = run_karst(&[
        "export-steps",
        lh_str,
        "--env",
        "prod",
        "--state",
        db,
        "--workflow-id",
        "wf-cli-e2e",
        "--cutoff",
        "2026-10-31 00:00:00",
    ]);
    assert!(
        out.status.success(),
        "export-steps stderr: {}",
        stderr_str(&out)
    );
    let raw_steps = stdout_str(&out);
    let step_lines: Vec<String> = raw_steps
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('{'))
        .map(|l| l.trim_end_matches(',').to_string())
        .collect();
    assert!(!step_lines.is_empty());

    // 2. Execute every exported step via `karst exec-step --state <fresh.db> --dry-run`
    for (idx, line) in step_lines.iter().enumerate() {
        let step_file = tmp.path().join(format!("step_{idx}.json"));
        fs::write(&step_file, line).unwrap();
        let out = run_karst(&[
            "exec-step",
            "--payload",
            step_file.to_str().unwrap(),
            "--state",
            db,
            "--dry-run",
        ]);
        assert!(
            out.status.success(),
            "exec-step #{idx} failed: stdout={} stderr={}",
            stdout_str(&out),
            stderr_str(&out)
        );
        let resp = parse_json(&stdout_str(&out)).expect("exec-step JSON response");
        assert_eq!(resp.get("status").and_then(JsonValue::as_str), Some("ok"));
    }

    // 3. `status` confirms epoch=1 and all 3 models promoted
    let out = run_karst(&["status", "--state", db, "--env", "prod"]);
    assert!(out.status.success(), "status stderr: {}", stderr_str(&out));
    let status_txt = stdout_str(&out);
    assert!(
        status_txt.contains("Environment `prod` (epoch=1"),
        "unexpected status:\n{status_txt}"
    );
    assert!(status_txt.contains("silver.orders"));
    assert!(status_txt.contains("orders_daily_mv"));
    assert!(status_txt.contains("analytics.events"));

    // 4. `history` shows the applied plan
    let out = run_karst(&["history", "--state", db, "--env", "prod"]);
    assert!(out.status.success(), "history stderr: {}", stderr_str(&out));
    assert!(stdout_str(&out).contains("status=applied"));

    // 5. Subsequent `plan --state` classifies every model as `no_change`
    let out = run_karst(&["plan", lh_str, "--env", "prod", "--state", db]);
    assert!(out.status.success(), "plan stderr: {}", stderr_str(&out));
    let plan_txt = stdout_str(&out);
    assert!(plan_txt.contains("State Diff vs `prod`"));
    let no_change_count = plan_txt
        .lines()
        .filter(|l| l.contains("=> no_change"))
        .count();
    assert_eq!(
        no_change_count, 3,
        "expected all 3 models no_change:\n{plan_txt}"
    );
}

#[test]
fn cli_stream_load_dry_run_custom_audit_exec_step_and_lsp_symbols() {
    let tmp = TempDir::new("karst_cli_e2e_phase4l");

    // 1. `karst stream-load --dry-run` against a CSV file
    let csv_path = tmp.path().join("countries.csv");
    fs::write(&csv_path, "US,United States\nDE,Germany\n").unwrap();
    let out = run_karst(&[
        "stream-load",
        csv_path.to_str().unwrap(),
        "--database",
        "analytics",
        "--table",
        "countries",
        "--columns",
        "code,country_name",
        "--label",
        "lbl_countries_1",
        "--dry-run",
    ]);
    assert!(
        out.status.success(),
        "stream-load stderr: {}",
        stderr_str(&out)
    );
    let sl_json = parse_json(&stdout_str(&out)).expect("stream-load dry_run JSON");
    assert_eq!(
        sl_json.get("status").and_then(JsonValue::as_str),
        Some("dry_run")
    );
    assert_eq!(
        sl_json.get("database").and_then(JsonValue::as_str),
        Some("analytics")
    );
    assert_eq!(
        sl_json.get("table").and_then(JsonValue::as_str),
        Some("countries")
    );
    assert_eq!(
        sl_json.get("label").and_then(JsonValue::as_str),
        Some("lbl_countries_1")
    );
    assert!(
        sl_json
            .get("bytes")
            .and_then(JsonValue::as_i64)
            .is_some_and(|b| b > 0),
        "expected non-zero bytes: {}",
        stdout_str(&out)
    );

    // 2. Mini project with custom `AUDIT positive_revenue()` -> `export-steps` -> standalone `exec-step`
    let proj_dir = tmp.path().join("audit_proj");
    fs::create_dir_all(proj_dir.join("models")).unwrap();
    fs::create_dir_all(proj_dir.join("audits")).unwrap();
    fs::write(
        proj_dir.join("karst.toml"),
        "project = \"audit_proj\"\n\
         default_env = \"dev\"\n\
         default_metalake = \"ml\"\n\
         default_catalog = \"lakehouse\"\n\
         default_schema = \"silver\"\n",
    )
    .unwrap();
    fs::write(
        proj_dir.join("audits/positive_revenue.sql"),
        "AUDIT (\n  name positive_revenue\n);\n\nSELECT *\nFROM @this_model\nWHERE avg_item_price < 0;\n",
    )
    .unwrap();
    let model_src = "\
MODEL (
  name lakehouse.silver.orders,
  kind FULL,
  audits (positive_revenue())
);

WITH cleaned AS (
  SELECT 1 AS order_id, 10.0 AS avg_item_price
)
SELECT order_id, avg_item_price FROM cleaned;
";
    fs::write(proj_dir.join("models/orders.sql"), model_src).unwrap();

    let out = run_karst(&[
        "export-steps",
        proj_dir.to_str().unwrap(),
        "--env",
        "dev",
        "--workflow-id",
        "wf-audit-4l",
    ]);
    assert!(
        out.status.success(),
        "export-steps stderr: {}",
        stderr_str(&out)
    );
    let step_lines: Vec<String> = stdout_str(&out)
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('{'))
        .map(|l| l.trim_end_matches(',').to_string())
        .collect();
    let audit_step_raw = step_lines
        .iter()
        .find(|raw| {
            parse_json(raw)
                .ok()
                .and_then(|v| {
                    v.get("step_kind")
                        .and_then(JsonValue::as_str)
                        .map(str::to_string)
                })
                .as_deref()
                == Some("RunAudit")
        })
        .expect("exported RunAudit step");
    let audit_step_json = parse_json(audit_step_raw).unwrap();
    let compiled_sql = audit_step_json
        .get("sql")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    assert!(
        compiled_sql.contains("avg_item_price < 0"),
        "expected compiled custom audit SQL in TemporalStepRequest: {audit_step_raw}"
    );

    let audit_payload = tmp.path().join("audit_step.json");
    fs::write(&audit_payload, audit_step_raw).unwrap();
    let out = run_karst(&[
        "exec-step",
        "--payload",
        audit_payload.to_str().unwrap(),
        "--dry-run",
    ]);
    assert!(
        out.status.success(),
        "exec-step audit stderr: {}",
        stderr_str(&out)
    );
    let exec_resp = parse_json(&stdout_str(&out)).expect("exec-step response JSON");
    assert_eq!(
        exec_resp.get("status").and_then(JsonValue::as_str),
        Some("ok")
    );
    assert_eq!(
        exec_resp.get("audit_passed").and_then(JsonValue::as_bool),
        Some(true)
    );

    // 3. `karst lsp` `textDocument/documentSymbol` returns model + CTE child
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stream = [
            frame_lsp(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#),
            frame_lsp(&format!(
                r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"file:///tmp/orders_4l.sql","languageId":"sql","version":1,"text":{}}}}}}}"#,
                JsonValue::String(model_src.to_string()).to_json_string()
            )),
            frame_lsp(r#"{"jsonrpc":"2.0","id":2,"method":"textDocument/documentSymbol","params":{"textDocument":{"uri":"file:///tmp/orders_4l.sql"}}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ]
        .concat();
        stdin.write_all(stream.as_bytes()).expect("write lsp stdin");
        stdin.flush().expect("flush lsp stdin");
    }

    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp stderr: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut msgs = Vec::new();
    while let Some(raw) = read_lsp_message(&mut reader).expect("read lsp msg") {
        msgs.push(parse_json(&raw).expect("parse lsp json"));
    }
    let sym_resp = msgs
        .iter()
        .find(|m| m.get("id").and_then(JsonValue::as_i64) == Some(2))
        .expect("documentSymbol response id=2");
    let syms = sym_resp
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("documentSymbol array");
    let model_sym = syms
        .iter()
        .find(|s| s.get("name").and_then(JsonValue::as_str) == Some("lakehouse.silver.orders"))
        .expect("model outline symbol");
    let children = model_sym
        .get("children")
        .and_then(JsonValue::as_array)
        .expect("model children");
    assert!(
        children
            .iter()
            .any(|c| c.get("name").and_then(JsonValue::as_str) == Some("cleaned")),
        "expected CTE `cleaned` child symbol in {syms:?}"
    );
}

#[test]
fn cli_downstream_lineage_standalone_audit_and_lsp_references() {
    let lh = fs::canonicalize(lakehouse_dir()).expect("canonical lakehouse path");
    let lh_str = lh.to_str().unwrap();

    // 1. Downstream column lineage JSON from bronze catalog source
    let out = run_karst(&[
        "lineage",
        lh_str,
        "lakehouse.bronze.orders_raw.net_revenue",
        "--downstream",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "lineage --downstream --json stderr: {}",
        stderr_str(&out)
    );
    let lin_json = parse_json(&stdout_str(&out)).expect("lineage JSON");
    let downstream = lin_json
        .get("downstream")
        .and_then(JsonValue::as_array)
        .expect("downstream array");
    assert!(
        downstream.iter().any(|h| {
            h.get("to_table").and_then(JsonValue::as_str) == Some("prod_ml.lakehouse.silver.orders")
                && h.get("to_column").and_then(JsonValue::as_str) == Some("avg_item_price")
        }),
        "missing silver.orders hop: {downstream:?}"
    );
    assert!(
        downstream.iter().any(|h| {
            h.get("to_table").and_then(JsonValue::as_str)
                == Some("prod_ml.internal.gold.orders_daily_mv")
                && h.get("to_column").and_then(JsonValue::as_str) == Some("total_avg_price")
        }),
        "missing orders_daily_mv hop: {downstream:?}"
    );

    // 2. Standalone `karst audit --render-only --json` and `--dry-run --json`
    let out = run_karst(&[
        "audit",
        lh_str,
        "--model",
        "silver.orders",
        "--render-only",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "audit --render-only stderr: {}",
        stderr_str(&out)
    );
    let render_json = parse_json(&stdout_str(&out)).expect("audit render JSON");
    let rendered = render_json.as_array().expect("audit render array");
    assert!(
        rendered.iter().any(|r| {
            r.get("audit").and_then(JsonValue::as_str) == Some("not_null(order_id)")
                && r.get("sql")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|s| s.contains("SELECT"))
        }),
        "missing not_null audit render: {rendered:?}"
    );
    assert!(
        rendered.iter().any(|r| {
            r.get("audit").and_then(JsonValue::as_str) == Some("unique_values(order_id)")
                && r.get("sql")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|s| s.contains("SELECT"))
        }),
        "missing unique_values audit render: {rendered:?}"
    );

    let out = run_karst(&[
        "audit",
        lh_str,
        "--model",
        "silver.orders",
        "--dry-run",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "audit --dry-run stderr: {}",
        stderr_str(&out)
    );
    let dry_json = parse_json(&stdout_str(&out)).expect("audit dry-run JSON");
    let dry_rows = dry_json.as_array().expect("audit dry-run array");
    assert!(!dry_rows.is_empty());
    assert!(
        dry_rows
            .iter()
            .all(|r| r.get("passed").and_then(JsonValue::as_bool) == Some(true)),
        "expected all audits passed in dry-run: {dry_rows:?}"
    );

    // 3. `karst lsp` `textDocument/references` over stdio finds gold consumer
    let root_uri = format!("file://{}", lh.display());
    let silver_path = lh.join("models/silver_orders.sql");
    let silver_uri = format!("file://{}", silver_path.display());
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stream = [
            frame_lsp(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
            )),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#),
            frame_lsp(&format!(
                r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{silver_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
                JsonValue::String(silver_src).to_json_string()
            )),
            frame_lsp(&format!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/references","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":2,"character":10}},"context":{{"includeDeclaration":false}}}}}}"#
            )),
            frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ]
        .concat();
        stdin.write_all(stream.as_bytes()).expect("write lsp stdin");
        stdin.flush().expect("flush lsp stdin");
    }

    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp stderr: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut msgs = Vec::new();
    while let Some(raw) = read_lsp_message(&mut reader).expect("read lsp msg") {
        msgs.push(parse_json(&raw).expect("parse lsp json"));
    }
    let refs_resp = msgs
        .iter()
        .find(|m| m.get("id").and_then(JsonValue::as_i64) == Some(2))
        .expect("references response id=2");
    let locs = refs_resp
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("references array");
    assert!(
        locs.iter().any(|l| {
            l.get("uri")
                .and_then(JsonValue::as_str)
                .is_some_and(|u| u.ends_with("models/gold_orders_mv.sql"))
        }),
        "expected gold_orders_mv.sql reference in {locs:?}"
    );
}

#[test]
fn cli_env_diff_snowflake_transpile_and_lsp_rename() {
    let tmp = TempDir::new("karst_cli_e2e_phase4n");
    let proj_dir = tmp.path().join("diff_proj");
    let state_db = tmp.path().join("state.db");
    let proj = proj_dir.to_str().unwrap();
    let db = state_db.to_str().unwrap();

    // 1. Scaffold project & apply v1 to `prod`
    let out = run_karst(&["init", proj]);
    assert!(out.status.success(), "init stderr: {}", stderr_str(&out));
    let out = run_karst(&["apply", proj, "--env", "prod", "--state", db, "--dry-run"]);
    assert!(
        out.status.success(),
        "apply prod stderr: {}",
        stderr_str(&out)
    );

    // Mutate `models/orders.sql` to add `'v2' AS rev` and apply v2 to `pr_99`
    let orders_path = proj_dir.join("models/orders.sql");
    let orig_orders = fs::read_to_string(&orders_path).unwrap();
    let updated_orders = orig_orders.replace(
        "@safe_div(o.net_revenue, o.item_count) AS avg_item_price",
        "@safe_div(o.net_revenue, o.item_count) AS avg_item_price,\n  'v2' AS rev",
    );
    assert_ne!(orig_orders, updated_orders);
    fs::write(&orders_path, updated_orders).unwrap();

    let out = run_karst(&["apply", proj, "--env", "pr_99", "--state", db, "--dry-run"]);
    assert!(
        out.status.success(),
        "apply pr_99 stderr: {}",
        stderr_str(&out)
    );

    // 2. Run `karst diff --state <db> --from prod --to pr_99 --json`
    let out = run_karst(&[
        "diff", "--state", db, "--from", "prod", "--to", "pr_99", "--json",
    ]);
    assert!(out.status.success(), "diff stderr: {}", stderr_str(&out));
    let diff_json = parse_json(&stdout_str(&out)).expect("diff JSON");
    let models = diff_json
        .get("models")
        .and_then(JsonValue::as_array)
        .expect("diff models array");
    let orders_diff = models
        .iter()
        .find(|m| {
            m.get("model")
                .and_then(JsonValue::as_str)
                .is_some_and(|n| n.ends_with("gold.orders"))
        })
        .expect("orders diff entry");
    assert_ne!(
        orders_diff.get("status").and_then(JsonValue::as_str),
        Some("no_change")
    );
    let added_cols = orders_diff
        .get("added_columns")
        .and_then(JsonValue::as_array)
        .expect("added_columns array");
    assert!(
        added_cols.iter().any(|c| c.as_str() == Some("rev")),
        "expected `rev` in added_columns: {added_cols:?}"
    );
    let cc_diff = models
        .iter()
        .find(|m| {
            m.get("model")
                .and_then(JsonValue::as_str)
                .is_some_and(|n| n.ends_with("raw.country_codes"))
        })
        .expect("country_codes diff entry");
    assert_eq!(
        cc_diff.get("status").and_then(JsonValue::as_str),
        Some("no_change")
    );

    // 3. `karst transpile --from snowflake --explain`
    let sf_file = tmp.path().join("snowflake_query.sql");
    fs::write(
        &sf_file,
        "SELECT IFF(a > 0, NVL(b, 0), ZEROIFNULL(c)) AS v, DATEADD(day, 7, ts) AS d, CAST(payload AS VARIANT) AS p FROM sf_tbl;",
    )
    .unwrap();
    let out = run_karst(&[
        "transpile",
        sf_file.to_str().unwrap(),
        "--from",
        "snowflake",
        "--explain",
    ]);
    assert!(
        out.status.success(),
        "snowflake transpile stderr: {}",
        stderr_str(&out)
    );
    let trans_out = stdout_str(&out);
    assert!(trans_out.contains("IF("), "expected IF(: {trans_out}");
    assert!(
        trans_out.contains("COALESCE("),
        "expected COALESCE(: {trans_out}"
    );
    assert!(
        trans_out.contains("DATE_ADD("),
        "expected DATE_ADD(: {trans_out}"
    );
    assert!(
        trans_out.contains("INTERVAL 7 DAY"),
        "expected INTERVAL 7 DAY: {trans_out}"
    );
    assert!(
        trans_out.contains("AS JSON"),
        "expected AS JSON: {trans_out}"
    );

    // 4. `karst lsp` `textDocument/rename` updates macro across workspace files
    let lh = fs::canonicalize(lakehouse_dir()).expect("canonical lakehouse path");
    let root_uri = format!("file://{}", lh.display());
    let math_path = lh.join("macros/math.sql");
    let math_uri = format!("file://{}", math_path.display());
    let silver_uri = format!("file://{}", lh.join("models/silver_orders.sql").display());
    let math_src = fs::read_to_string(&math_path).unwrap();

    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stream = [
            frame_lsp(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
            )),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#),
            frame_lsp(&format!(
                r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{math_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
                JsonValue::String(math_src).to_json_string()
            )),
            frame_lsp(&format!(
                r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/rename","params":{{"textDocument":{{"uri":"{math_uri}"}},"position":{{"line":1,"character":8}},"newName":"safe_divide"}}}}"#
            )),
            frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ]
        .concat();
        stdin.write_all(stream.as_bytes()).expect("write lsp stdin");
        stdin.flush().expect("flush lsp stdin");
    }

    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp stderr: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut msgs = Vec::new();
    while let Some(raw) = read_lsp_message(&mut reader).expect("read lsp msg") {
        msgs.push(parse_json(&raw).expect("parse lsp json"));
    }
    let rename_resp = msgs
        .iter()
        .find(|m| m.get("id").and_then(JsonValue::as_i64) == Some(2))
        .expect("rename response id=2");
    let changes = rename_resp
        .get("result")
        .and_then(|r| r.get("changes"))
        .and_then(JsonValue::as_object)
        .expect("WorkspaceEdit changes map");
    assert!(changes.contains_key(&math_uri), "missing math.sql edit");
    assert!(
        changes.contains_key(&silver_uri),
        "missing silver_orders.sql edit"
    );
}

#[test]
fn cli_docs_bigquery_transpile_and_lsp_workspace_symbol() {
    let tmp = TempDir::new("karst_cli_e2e_phase4o");
    let lh = fs::canonicalize(lakehouse_dir()).expect("canonical lakehouse path");
    let lh_str = lh.to_str().unwrap();

    // 1. `karst docs` Markdown output written to file
    let doc_md = tmp.path().join("catalog.md");
    let out = run_karst(&[
        "docs",
        lh_str,
        "--format",
        "md",
        "--out",
        doc_md.to_str().unwrap(),
    ]);
    assert!(out.status.success(), "docs md stderr: {}", stderr_str(&out));
    let md_txt = fs::read_to_string(&doc_md).expect("read catalog.md");
    assert!(
        md_txt.contains("flowchart LR"),
        "missing mermaid graph:\n{md_txt}"
    );
    assert!(
        md_txt.contains("silver.orders"),
        "missing silver.orders:\n{md_txt}"
    );
    assert!(
        md_txt.contains("avg_item_price"),
        "missing avg_item_price:\n{md_txt}"
    );
    assert!(md_txt.contains("@safe_div"), "missing @safe_div:\n{md_txt}");
    assert!(
        md_txt.contains("positive_revenue"),
        "missing positive_revenue:\n{md_txt}"
    );

    // 2. `karst docs --select +orders_daily_mv --format json`
    let out = run_karst(&[
        "docs",
        lh_str,
        "--select",
        "+orders_daily_mv",
        "--format",
        "json",
    ]);
    assert!(
        out.status.success(),
        "docs json stderr: {}",
        stderr_str(&out)
    );
    let docs_json = parse_json(&stdout_str(&out)).expect("docs JSON");
    let models = docs_json
        .get("models")
        .and_then(JsonValue::as_array)
        .expect("docs models array");
    assert_eq!(models.len(), 2, "expected 2 selected models: {models:?}");
    let macros = docs_json
        .get("macros")
        .and_then(JsonValue::as_array)
        .expect("docs macros array");
    assert!(!macros.is_empty());
    let audits = docs_json
        .get("audits")
        .and_then(JsonValue::as_array)
        .expect("docs audits array");
    assert!(!audits.is_empty());

    // 3. `karst transpile --from bigquery --explain`
    let bq_file = tmp.path().join("bq_query.sql");
    fs::write(
        &bq_file,
        "SELECT SAFE_DIVIDE(a, b) AS ratio, FORMAT_TIMESTAMP('%Y-%m-%d', ts) AS d, DATE_TRUNC(ts, DAY) AS dt, SAFE_CAST(id AS INT64) AS uid FROM bq_tbl WHERE REGEXP_CONTAINS(path, '^/v1');",
    )
    .unwrap();
    let out = run_karst(&[
        "transpile",
        bq_file.to_str().unwrap(),
        "--from",
        "bigquery",
        "--explain",
    ]);
    assert!(
        out.status.success(),
        "bigquery transpile stderr: {}",
        stderr_str(&out)
    );
    let trans_out = stdout_str(&out);
    assert!(trans_out.contains("IF("), "expected IF(: {trans_out}");
    assert!(
        trans_out.contains("DATE_FORMAT(ts, '%Y-%m-%d')"),
        "expected DATE_FORMAT: {trans_out}"
    );
    assert!(
        trans_out.contains("DATE_TRUNC(ts, 'day')"),
        "expected DATE_TRUNC: {trans_out}"
    );
    assert!(
        trans_out.contains("TRY_CAST(id AS BIGINT)"),
        "expected TRY_CAST: {trans_out}"
    );
    assert!(trans_out.contains("REGEXP"), "expected REGEXP: {trans_out}");

    // 4. `karst lsp` `workspace/symbol` searches disk workspace for `safe_div`
    let root_uri = format!("file://{}", lh.display());
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stream = [
            frame_lsp(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
            )),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","id":2,"method":"workspace/symbol","params":{"query":"safe_div"}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ]
        .concat();
        stdin.write_all(stream.as_bytes()).expect("write lsp stdin");
        stdin.flush().expect("flush lsp stdin");
    }

    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp stderr: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut msgs = Vec::new();
    while let Some(raw) = read_lsp_message(&mut reader).expect("read lsp msg") {
        msgs.push(parse_json(&raw).expect("parse lsp json"));
    }
    let sym_resp = msgs
        .iter()
        .find(|m| m.get("id").and_then(JsonValue::as_i64) == Some(2))
        .expect("workspace/symbol response id=2");
    let syms = sym_resp
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("workspace/symbol array");
    assert!(
        syms.iter().any(|s| {
            s.get("name").and_then(JsonValue::as_str) == Some("@safe_div")
                && s.get("location")
                    .and_then(|l| l.get("uri"))
                    .and_then(JsonValue::as_str)
                    .is_some_and(|u| u.ends_with("macros/math.sql"))
        }),
        "expected @safe_div from macros/math.sql in {syms:?}"
    );
}

#[test]
fn cli_validate_batch_migrate_and_lsp_code_action() {
    let tmp = TempDir::new("karst_cli_e2e_phase4p");
    let lh = fs::canonicalize(lakehouse_dir()).expect("canonical lakehouse path");
    let lh_str = lh.to_str().unwrap();

    // 1. `karst validate examples/lakehouse --json` passes with 0 errors
    let out = run_karst(&["validate", lh_str, "--json"]);
    assert!(
        out.status.success(),
        "validate lakehouse stderr: {}",
        stderr_str(&out)
    );
    let val_ok = parse_json(&stdout_str(&out)).expect("validate ok JSON");
    assert_eq!(val_ok.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        val_ok.get("models_checked").and_then(JsonValue::as_i64),
        Some(3)
    );
    assert!(val_ok
        .get("errors")
        .and_then(JsonValue::as_array)
        .is_some_and(<[_]>::is_empty));

    // 2. `karst validate` on an invalid Iceberg model with LARGEINT exits 1 & emits JSON error
    let bad_proj = tmp.path().join("bad_proj");
    fs::create_dir_all(bad_proj.join("models")).unwrap();
    fs::write(
        bad_proj.join("karst.toml"),
        "[project]\nname = \"bad_proj\"\ndefault_env = \"dev\"\n",
    )
    .unwrap();
    fs::write(
        bad_proj.join("models/bad_iceberg.sql"),
        "MODEL (\n  name lakehouse.silver.bad_tbl,\n  kind FULL,\n  storage ICEBERG ()\n);\nSELECT CAST(1 AS LARGEINT) AS big_id;\n",
    )
    .unwrap();
    let out = run_karst(&["validate", bad_proj.to_str().unwrap(), "--json"]);
    assert!(
        !out.status.success(),
        "expected broken project validate to exit non-zero"
    );
    let val_bad = parse_json(&stdout_str(&out)).expect("validate failure JSON");
    assert_eq!(val_bad.get("ok").and_then(JsonValue::as_bool), Some(false));
    assert!(val_bad
        .get("errors")
        .and_then(JsonValue::as_array)
        .is_some_and(|e| !e.is_empty()));

    // 3. `karst migrate --from snowflake --out <dir> --json` transpiles nested directory
    let in_dir = tmp.path().join("sf_in");
    let out_dir = tmp.path().join("doris_out");
    fs::create_dir_all(in_dir.join("sub")).unwrap();
    fs::write(
        in_dir.join("sub/a.sql"),
        "SELECT IFF(x > 0, NVL(y, 0), ZEROIFNULL(z)) AS v FROM tbl_a;",
    )
    .unwrap();
    fs::write(
        in_dir.join("b.sql"),
        "SELECT DATEADD(day, 3, ts) AS d, CAST(meta AS VARIANT) AS m FROM tbl_b;",
    )
    .unwrap();
    let out = run_karst(&[
        "migrate",
        in_dir.to_str().unwrap(),
        "--from",
        "snowflake",
        "--out",
        out_dir.to_str().unwrap(),
        "--json",
    ]);
    assert!(out.status.success(), "migrate stderr: {}", stderr_str(&out));
    let mig_json = parse_json(&stdout_str(&out)).expect("migrate JSON");
    assert_eq!(
        mig_json.get("succeeded").and_then(JsonValue::as_i64),
        Some(2)
    );
    assert_eq!(mig_json.get("failed").and_then(JsonValue::as_i64), Some(0));
    let a_out = fs::read_to_string(out_dir.join("sub/a.sql")).expect("read sub/a.sql");
    assert!(a_out.contains("IF("), "expected IF( in {a_out}");
    assert!(a_out.contains("COALESCE("), "expected COALESCE( in {a_out}");
    let b_out = fs::read_to_string(out_dir.join("b.sql")).expect("read b.sql");
    assert!(b_out.contains("DATE_ADD("), "expected DATE_ADD( in {b_out}");
    assert!(b_out.contains("AS JSON"), "expected AS JSON in {b_out}");

    // 4. `karst lsp` `textDocument/codeAction` returns `Format SQL with Karst`
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");

    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stream = [
            frame_lsp(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":"file:///tmp/unfmt_4p.sql","languageId":"sql","version":1,"text":"select a,b from tbl;"}}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","id":2,"method":"textDocument/codeAction","params":{"textDocument":{"uri":"file:///tmp/unfmt_4p.sql"},"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":20}},"context":{"diagnostics":[]}}}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
            frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ]
        .concat();
        stdin.write_all(stream.as_bytes()).expect("write lsp stdin");
        stdin.flush().expect("flush lsp stdin");
    }

    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp stderr: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut msgs = Vec::new();
    while let Some(raw) = read_lsp_message(&mut reader).expect("read lsp msg") {
        msgs.push(parse_json(&raw).expect("parse lsp json"));
    }
    let ca_resp = msgs
        .iter()
        .find(|m| m.get("id").and_then(JsonValue::as_i64) == Some(2))
        .expect("codeAction response id=2");
    let actions = ca_resp
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("codeAction array");
    assert!(
        actions.iter().any(|a| {
            a.get("title").and_then(JsonValue::as_str) == Some("Format SQL with Karst")
        }),
        "expected Format SQL with Karst action in {actions:?}"
    );
}

#[test]
fn cli_clickhouse_transpile_dir_fmt_and_lsp_semantic_tokens() {
    let dir = TempDir::new("phase4q");
    let ch_sql = dir.path().join("ch.sql");
    fs::write(
        &ch_sql,
        "SELECT ifNull(a, 0), uniqExact(user_id), toStartOfDay(ts) FROM events;",
    )
    .expect("write ch.sql");

    let transpile_out = run_karst(&[
        "transpile",
        ch_sql.to_str().unwrap(),
        "--from",
        "clickhouse",
        "--explain",
    ]);
    assert!(
        transpile_out.status.success(),
        "clickhouse transpile failed: {}",
        stderr_str(&transpile_out)
    );
    let transpiled = stdout_str(&transpile_out);
    assert!(
        transpiled.contains("COALESCE")
            && transpiled.contains("COUNT(DISTINCT")
            && transpiled.contains("DATE_TRUNC(ts, 'day')"),
        "expected ClickHouse rewrites in:\n{transpiled}"
    );
    assert!(
        stderr_str(&transpile_out).contains("clickhouse"),
        "expected clickhouse provenance in:\n{}",
        stderr_str(&transpile_out)
    );

    let fmt_dir = dir.path().join("fmt_proj");
    let sub_dir = fmt_dir.join("nested");
    fs::create_dir_all(&sub_dir).expect("create fmt_proj/nested");
    let f1 = fmt_dir.join("a.sql");
    let f2 = sub_dir.join("b.sql");
    fs::write(&f1, "select   a,b  from   t;").expect("write a.sql");
    fs::write(&f2, "select  1  from dual;").expect("write b.sql");

    let check_before = run_karst(&["fmt", fmt_dir.to_str().unwrap(), "--check"]);
    assert!(
        !check_before.status.success(),
        "expected fmt --check to exit non-zero on unformatted files"
    );

    let write_out = run_karst(&["fmt", fmt_dir.to_str().unwrap(), "--write"]);
    assert!(
        write_out.status.success(),
        "fmt --write failed: {}",
        stderr_str(&write_out)
    );

    let check_after = run_karst(&["fmt", fmt_dir.to_str().unwrap(), "--check"]);
    assert!(
        check_after.status.success(),
        "expected fmt --check to pass after --write, stderr: {}",
        stderr_str(&check_after)
    );

    let uri = "file:///cli_semantic.sql";
    let lsp_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"sql","version":1,"text":"-- note\nSELECT @safe_div(x, 2) FROM tbl;"}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/semanticTokens/full","params":{{"textDocument":{{"uri":"{uri}"}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lsp_payload.as_bytes())
        .expect("write lsp payload");
    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp failed: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_tokens = false;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let data = json
                .get("result")
                .and_then(|r| r.get("data"))
                .and_then(JsonValue::as_array)
                .expect("semanticTokens data array");
            assert!(!data.is_empty() && data.len().is_multiple_of(5));
            found_tokens = true;
        }
    }
    assert!(found_tokens, "expected id=2 semanticTokens/full response");
}

#[test]
fn cli_duckdb_transpile_inspect_and_lsp_signature_help() {
    let dir = TempDir::new("phase4r");
    let duck_sql = dir.path().join("duck.sql");
    fs::write(
        &duck_sql,
        "SELECT STRING_AGG(tag, ','), STRFTIME(ts, '%Y-%m-%d'), DATE_DIFF('day', a, b), CAST(x AS HUGEINT) FROM events;",
    )
    .expect("write duck.sql");

    let transpile_out = run_karst(&[
        "transpile",
        duck_sql.to_str().unwrap(),
        "--from",
        "duckdb",
        "--explain",
    ]);
    assert!(
        transpile_out.status.success(),
        "duckdb transpile failed: {}",
        stderr_str(&transpile_out)
    );
    let transpiled = stdout_str(&transpile_out);
    assert!(
        transpiled.contains("GROUP_CONCAT")
            && transpiled.contains("DATE_FORMAT")
            && transpiled.contains("DATEDIFF(b, a)")
            && transpiled.contains("AS LARGEINT"),
        "expected DuckDB rewrites in:\n{transpiled}"
    );
    assert!(
        stderr_str(&transpile_out).contains("duckdb"),
        "expected duckdb provenance in:\n{}",
        stderr_str(&transpile_out)
    );

    let lakehouse = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let inspect_json_out = run_karst(&["inspect", lakehouse.to_str().unwrap(), "--json"]);
    assert!(
        inspect_json_out.status.success(),
        "karst inspect --json failed: {}",
        stderr_str(&inspect_json_out)
    );
    let inspect_json = parse_json(&stdout_str(&inspect_json_out)).expect("parse inspect JSON");
    assert_eq!(
        inspect_json.get("project").and_then(JsonValue::as_str),
        Some("lakehouse")
    );
    let macros = inspect_json
        .get("macros")
        .and_then(JsonValue::as_array)
        .expect("inspect macros array");
    assert!(
        macros
            .iter()
            .any(|m| m.get("name").and_then(JsonValue::as_str) == Some("safe_div")),
        "expected safe_div in {macros:?}"
    );
    let models = inspect_json
        .get("models")
        .and_then(JsonValue::as_array)
        .expect("inspect models array");
    let orders_model = models
        .iter()
        .find(|m| {
            m.get("name").and_then(JsonValue::as_str) == Some("prod_ml.lakehouse.silver.orders")
        })
        .expect("expected prod_ml.lakehouse.silver.orders in inspect output");
    assert!(
        !orders_model
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .is_empty()
            && !orders_model
                .get("data_hash")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .is_empty()
    );
    assert!(!orders_model
        .get("columns")
        .and_then(JsonValue::as_array)
        .unwrap()
        .is_empty());
    assert!(!orders_model
        .get("external_sources")
        .and_then(JsonValue::as_array)
        .unwrap()
        .is_empty());
    assert!(!orders_model
        .get("downstream")
        .and_then(JsonValue::as_array)
        .unwrap()
        .is_empty());
    let mv_model = models
        .iter()
        .find(|m| {
            m.get("name")
                .and_then(JsonValue::as_str)
                .is_some_and(|n| n.ends_with(".orders_daily_mv"))
        })
        .expect("expected orders_daily_mv in inspect output");
    assert!(!mv_model
        .get("upstream")
        .and_then(JsonValue::as_array)
        .unwrap()
        .is_empty());

    let inspect_text_out =
        run_karst(&["inspect", lakehouse.to_str().unwrap(), "--model", "orders"]);
    assert!(
        inspect_text_out.status.success(),
        "karst inspect --model failed: {}",
        stderr_str(&inspect_text_out)
    );
    let inspect_text = stdout_str(&inspect_text_out);
    assert!(
        inspect_text.contains("lakehouse.silver.orders") && inspect_text.contains("SELECT"),
        "expected orders summary + expanded SQL in:\n{inspect_text}"
    );

    let uri = "file:///cli_sig.sql";
    let lsp_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"sql","version":1,"text":"SELECT DATE_TRUNC(ts, 'day');"}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/signatureHelp","params":{{"textDocument":{{"uri":"{uri}"}},"position":{{"line":0,"character":23}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lsp_payload.as_bytes())
        .expect("write lsp payload");
    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp failed: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_sig = false;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let res = json.get("result").expect("signatureHelp result");
            assert_eq!(
                res.get("activeParameter").and_then(JsonValue::as_i64),
                Some(1)
            );
            let sigs = res
                .get("signatures")
                .and_then(JsonValue::as_array)
                .expect("signatures array");
            assert_eq!(
                sigs[0].get("label").and_then(JsonValue::as_str),
                Some("DATE_TRUNC(datetime, unit)")
            );
            found_sig = true;
        }
    }
    assert!(found_sig, "expected id=2 signatureHelp response");
}

#[test]
fn cli_mysql_transpile_and_lsp_folding_inlay_hints() {
    let dir = TempDir::new("phase4s");
    let mysql_file = dir.path().join("mysql.sql");
    fs::write(
        &mysql_file,
        "SELECT IFNULL(a, 0), ISNULL(deleted_at), JSON_UNQUOTE(JSON_EXTRACT(meta, '$.plan')), REGEXP_LIKE(p, '^/api'), CAST(x AS BIGINT UNSIGNED) FROM tbl;",
    )
    .expect("write mysql.sql");

    let transpile_out = run_karst(&[
        "transpile",
        mysql_file.to_str().unwrap(),
        "--from",
        "mysql",
        "--explain",
    ]);
    assert!(
        transpile_out.status.success(),
        "mysql transpile failed: {}",
        stderr_str(&transpile_out)
    );
    let transpiled = stdout_str(&transpile_out);
    assert!(
        transpiled.contains("COALESCE")
            && transpiled.contains("deleted_at IS NULL")
            && transpiled.contains("JSON_EXTRACT_STRING")
            && transpiled.contains("p REGEXP '^/api'")
            && transpiled.contains("AS LARGEINT"),
        "expected MySQL rewrites in:\n{transpiled}"
    );
    assert!(
        stderr_str(&transpile_out).contains("mysql"),
        "expected mysql provenance in:\n{}",
        stderr_str(&transpile_out)
    );

    let root =
        fs::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"))
            .expect("canonicalize lakehouse");
    let root_uri = format!("file://{}", root.display());
    let doc_uri = format!("file://{}/models/cli_4s.sql", root.display());
    let doc_src = "-- c1\n-- c2\nSELECT @safe_div(a, b) FROM t;";
    let lsp_payload = format!(
        "{}{}{}{}{}{}",
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{doc_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
            JsonValue::String(doc_src.to_string()).to_json_string()
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/foldingRange","params":{{"textDocument":{{"uri":"{doc_uri}"}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/inlayHint","params":{{"textDocument":{{"uri":"{doc_uri}"}},"range":{{"start":{{"line":0,"character":0}},"end":{{"line":10,"character":0}}}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":4,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lsp_payload.as_bytes())
        .expect("write lsp payload");
    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp failed: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_fold = false;
    let mut found_inlay = false;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        match json.get("id").and_then(JsonValue::as_i64) {
            Some(2) => {
                let folds = json
                    .get("result")
                    .and_then(JsonValue::as_array)
                    .expect("foldingRange array");
                assert!(
                    folds.iter().any(|f| {
                        f.get("startLine").and_then(JsonValue::as_i64) == Some(0)
                            && f.get("endLine").and_then(JsonValue::as_i64) == Some(1)
                            && f.get("kind").and_then(JsonValue::as_str) == Some("comment")
                    }),
                    "expected comment fold in {folds:?}"
                );
                found_fold = true;
            }
            Some(3) => {
                let hints = json
                    .get("result")
                    .and_then(JsonValue::as_array)
                    .expect("inlayHint array");
                let labels: Vec<&str> = hints
                    .iter()
                    .filter_map(|h| h.get("label").and_then(JsonValue::as_str))
                    .collect();
                assert!(
                    labels.contains(&"num:") && labels.contains(&"den:"),
                    "expected num:/den: hints in {labels:?}"
                );
                found_inlay = true;
            }
            _ => {}
        }
    }
    assert!(found_fold, "expected id=2 foldingRange response");
    assert!(found_inlay, "expected id=3 inlayHint response");

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for rel in [
        "editors/vscode/package.json",
        "editors/vscode/language-configuration.json",
        "editors/vscode/syntaxes/karst-sql.tmLanguage.json",
    ] {
        let raw = fs::read_to_string(repo_root.join(rel)).expect("read editor json");
        parse_json(&raw).unwrap_or_else(|e| panic!("invalid JSON in {rel}: {e}"));
    }
}

#[test]
fn cli_redshift_transpile_explain_and_lsp_document_highlight() {
    let dir = TempDir::new("phase4t");
    let rs_file = dir.path().join("redshift.sql");
    fs::write(
        &rs_file,
        "SELECT NVL(a, 0), GETDATE(), CHARINDEX('x', s), JSON_EXTRACT_PATH_TEXT(meta, 'a', 'b'), CAST(m AS SUPER) FROM tbl;",
    )
    .expect("write redshift.sql");

    let transpile_out = run_karst(&[
        "transpile",
        rs_file.to_str().unwrap(),
        "--from",
        "redshift",
        "--explain",
    ]);
    assert!(
        transpile_out.status.success(),
        "redshift transpile failed: {}",
        stderr_str(&transpile_out)
    );
    let transpiled = stdout_str(&transpile_out);
    assert!(
        transpiled.contains("COALESCE")
            && transpiled.contains("NOW()")
            && transpiled.contains("LOCATE")
            && transpiled.contains("JSON_EXTRACT_STRING")
            && transpiled.contains("$.a.b")
            && transpiled.contains("AS JSON"),
        "expected Redshift rewrites in:\n{transpiled}"
    );
    assert!(
        stderr_str(&transpile_out).contains("redshift"),
        "expected redshift provenance in:\n{}",
        stderr_str(&transpile_out)
    );

    let lakehouse = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let explain_json_out = run_karst(&["explain", lakehouse.to_str().unwrap(), "--json"]);
    assert!(
        explain_json_out.status.success(),
        "karst explain --json failed: {}",
        stderr_str(&explain_json_out)
    );
    let explain_json = parse_json(&stdout_str(&explain_json_out)).expect("parse explain JSON");
    assert_eq!(
        explain_json.get("project").and_then(JsonValue::as_str),
        Some("lakehouse")
    );
    assert!(
        explain_json
            .get("step_count")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0)
            > 0
    );
    assert!(
        explain_json
            .get("critical_path_depth")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0)
            > 0
    );
    let steps = explain_json
        .get("steps")
        .and_then(JsonValue::as_array)
        .expect("steps array");
    assert!(!steps.is_empty());
    assert!(steps[0]
        .get("step_id")
        .and_then(JsonValue::as_str)
        .is_some());
    assert!(steps[0]
        .get("step_kind")
        .and_then(JsonValue::as_str)
        .is_some());
    assert!(steps[0]
        .get("task_queue")
        .and_then(JsonValue::as_str)
        .is_some());
    assert!(steps[0]
        .get("retry_safe")
        .and_then(JsonValue::as_bool)
        .is_some());
    assert!(steps[0]
        .get("depends_on")
        .and_then(JsonValue::as_array)
        .is_some());

    let explain_txt_out = run_karst(&[
        "explain",
        lakehouse.to_str().unwrap(),
        "--select",
        "+orders_daily_mv",
    ]);
    assert!(
        explain_txt_out.status.success(),
        "karst explain text failed: {}",
        stderr_str(&explain_txt_out)
    );
    let explain_txt = stdout_str(&explain_txt_out);
    assert!(
        explain_txt.contains("Explain Plan:") && explain_txt.contains("orders_daily_mv"),
        "expected Explain Plan summary in:\n{explain_txt}"
    );

    let uri = "file:///cli_hl.sql";
    let lsp_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"sql","version":1,"text":"WITH cte AS (SELECT a FROM t) SELECT a FROM cte;"}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/documentHighlight","params":{{"textDocument":{{"uri":"{uri}"}},"position":{{"line":0,"character":6}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lsp_payload.as_bytes())
        .expect("write lsp payload");
    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp failed: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_hl = false;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let hls = json
                .get("result")
                .and_then(JsonValue::as_array)
                .expect("documentHighlight array");
            assert_eq!(hls.len(), 2, "expected 2 cte highlights in {hls:?}");
            found_hl = true;
        }
    }
    assert!(found_hl, "expected id=2 documentHighlight response");
}

#[test]
fn cli_tsql_transpile_table_diff_and_lsp_selection_range() {
    let dir = TempDir::new("phase4u");
    let tsql_file = dir.path().join("tsql.sql");
    fs::write(
        &tsql_file,
        "SELECT ISNULL(a, 0), IIF(ok, 1, 0), GETDATE(), DATETRUNC(day, ts), CAST(x AS NVARCHAR(MAX)) FROM tbl;",
    )
    .expect("write tsql.sql");

    let transpile_out = run_karst(&[
        "transpile",
        tsql_file.to_str().unwrap(),
        "--from",
        "tsql",
        "--explain",
    ]);
    assert!(
        transpile_out.status.success(),
        "tsql transpile failed: {}",
        stderr_str(&transpile_out)
    );
    let transpiled = stdout_str(&transpile_out);
    assert!(
        transpiled.contains("COALESCE(a, 0)")
            && transpiled.contains("IF(ok, 1, 0)")
            && transpiled.contains("NOW()")
            && transpiled.contains("DATE_TRUNC(ts, 'day')")
            && transpiled.contains("AS STRING"),
        "expected T-SQL rewrites in:\n{transpiled}"
    );
    assert!(
        stderr_str(&transpile_out).contains("tsql"),
        "expected tsql provenance in:\n{}",
        stderr_str(&transpile_out)
    );

    let render_out = run_karst(&[
        "table-diff",
        "--source",
        "prod.orders",
        "--target",
        "pr_99.orders",
        "--key",
        "order_id",
        "--columns",
        "amount,status",
        "--render-only",
        "--json",
    ]);
    assert!(
        render_out.status.success(),
        "table-diff --render-only failed: {}",
        stderr_str(&render_out)
    );
    let rjson = parse_json(&stdout_str(&render_out)).expect("parse table-diff render JSON");
    assert_eq!(
        rjson.get("mode").and_then(JsonValue::as_str),
        Some("render_only")
    );
    let queries = rjson.get("queries").expect("queries object");
    let rc_sql = queries
        .get("row_count")
        .and_then(JsonValue::as_str)
        .expect("row_count sql");
    let miss_sql = queries
        .get("missing_in_target")
        .and_then(JsonValue::as_str)
        .expect("missing_in_target sql");
    let extra_sql = queries
        .get("extra_in_target")
        .and_then(JsonValue::as_str)
        .expect("extra_in_target sql");
    let vm_sql = queries
        .get("value_mismatch")
        .and_then(JsonValue::as_str)
        .expect("value_mismatch sql");
    assert!(miss_sql.contains("LEFT ANTI JOIN"));
    assert!(extra_sql.contains("LEFT ANTI JOIN"));
    assert!(vm_sql.contains("<=>"));
    for q in [rc_sql, miss_sql, extra_sql, vm_sql] {
        let parsed = karst_syntax::parse_file(q);
        assert!(
            parsed.diagnostics.is_empty(),
            "generated table-diff SQL failed parse: {q} -> {:?}",
            parsed.diagnostics
        );
    }

    let dry_out = run_karst(&[
        "table-diff",
        "--source",
        "prod.orders",
        "--target",
        "pr_99.orders",
        "--key",
        "order_id",
        "--dry-run",
        "--json",
    ]);
    assert!(
        dry_out.status.success(),
        "table-diff --dry-run failed: {}",
        stderr_str(&dry_out)
    );
    let djson = parse_json(&stdout_str(&dry_out)).expect("parse table-diff dry_run JSON");
    assert_eq!(
        djson.get("in_sync").and_then(JsonValue::as_bool),
        Some(true)
    );

    let uri = "file:///cli_sel.sql";
    let lsp_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"sql","version":1,"text":"WITH cte AS (SELECT (a + 1) FROM t) SELECT * FROM cte;"}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/selectionRange","params":{{"textDocument":{{"uri":"{uri}"}},"positions":[{{"line":0,"character":21}}]}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lsp_payload.as_bytes())
        .expect("write lsp payload");
    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp failed: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_sel = false;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let arr = json
                .get("result")
                .and_then(JsonValue::as_array)
                .expect("selectionRange array");
            assert_eq!(arr.len(), 1);
            let mut cur = Some(&arr[0]);
            let mut depth = 0usize;
            while let Some(node) = cur {
                depth += 1;
                cur = node.get("parent");
            }
            assert!(depth >= 3, "expected depth >= 3, got {depth}");
            found_sel = true;
        }
    }
    assert!(found_sel, "expected id=2 selectionRange response");
}

#[test]
fn cli_oracle_transpile_ci_check_and_lsp_code_lens() {
    let tmp = TempDir::new("karst_cli_4v_e2e");

    // 1. `karst transpile --from oracle --explain`
    let ora_path = tmp.path().join("ora_query.sql");
    fs::write(
        &ora_path,
        "CREATE TABLE ora_t (id NUMBER(9), label VARCHAR2(64));\n\
         SELECT NVL(label, 'none'), DECODE(id, 1, 'one', 'many'), SYSDATE(), label || '_v1' FROM ora_t;\n",
    )
    .unwrap();
    let tr_out = run_karst(&[
        "transpile",
        ora_path.to_str().unwrap(),
        "--from",
        "oracle",
        "--explain",
    ]);
    assert!(
        tr_out.status.success(),
        "transpile --from oracle failed: {}",
        stderr_str(&tr_out)
    );
    let tr_sql = stdout_str(&tr_out);
    assert!(tr_sql.contains("id INT"));
    assert!(tr_sql.contains("label VARCHAR(64)"));
    assert!(tr_sql.contains("COALESCE(label, 'none')"));
    assert!(tr_sql.contains("CASE WHEN id <=> 1 THEN 'one' ELSE 'many' END"));
    assert!(tr_sql.contains("NOW()"));
    assert!(tr_sql.contains("CONCAT(label, '_v1')"));

    // 2. `karst ci-check examples/lakehouse --json`
    let lh_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let ci_out = run_karst(&["ci-check", lh_dir.to_str().unwrap(), "--json"]);
    assert!(
        ci_out.status.success(),
        "ci-check examples/lakehouse failed: stdout={} stderr={}",
        stdout_str(&ci_out),
        stderr_str(&ci_out)
    );
    let ci_json = parse_json(&stdout_str(&ci_out)).expect("parse ci-check json");
    assert_eq!(
        ci_json.get("passed").and_then(JsonValue::as_bool),
        Some(true)
    );
    let checks = ci_json.get("checks").expect("ci-check checks");
    assert_eq!(
        checks
            .get("validate")
            .and_then(|c| c.get("ok"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        checks
            .get("test_render")
            .and_then(|c| c.get("ok"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        checks
            .get("audit_render")
            .and_then(|c| c.get("ok"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        checks
            .get("fmt")
            .and_then(|c| c.get("skipped"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    // 3. `karst ci-check --check-fmt` on a formatted vs unformatted temp project
    let proj_dir = tmp.path().join("fmt_proj");
    let init_out = run_karst(&["init", proj_dir.to_str().unwrap()]);
    assert!(
        init_out.status.success(),
        "init failed: {}",
        stderr_str(&init_out)
    );
    let fmt_write = run_karst(&["fmt", proj_dir.join("models").to_str().unwrap(), "--write"]);
    assert!(fmt_write.status.success());
    let fmt_macros = run_karst(&["fmt", proj_dir.join("macros").to_str().unwrap(), "--write"]);
    assert!(fmt_macros.status.success());

    let pass_fmt = run_karst(&[
        "ci-check",
        proj_dir.to_str().unwrap(),
        "--check-fmt",
        "--json",
    ]);
    assert!(
        pass_fmt.status.success(),
        "expected formatted ci-check --check-fmt pass: stdout={} stderr={}",
        stdout_str(&pass_fmt),
        stderr_str(&pass_fmt)
    );
    let pass_json = parse_json(&stdout_str(&pass_fmt)).unwrap();
    assert_eq!(
        pass_json
            .get("checks")
            .and_then(|c| c.get("fmt"))
            .and_then(|f| f.get("skipped"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    // Unformat `macros/math.sql` intentionally
    fs::write(
        proj_dir.join("macros/math.sql"),
        "macro safe_div(num,den) as case when @den=0 or @den is null then null else @num/@den end;",
    )
    .unwrap();
    let fail_fmt = run_karst(&[
        "ci-check",
        proj_dir.to_str().unwrap(),
        "--check-fmt",
        "--json",
    ]);
    assert!(
        !fail_fmt.status.success(),
        "expected unformatted ci-check --check-fmt to fail"
    );
    let fail_json = parse_json(&stdout_str(&fail_fmt)).unwrap();
    assert_eq!(
        fail_json.get("passed").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        fail_json
            .get("checks")
            .and_then(|c| c.get("fmt"))
            .and_then(|f| f.get("ok"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    // 4. `karst lsp` `textDocument/codeLens` on `examples/lakehouse/macros/math.sql`
    let lh_canon = fs::canonicalize(&lh_dir).unwrap();
    let root_uri = format!("file://{}", lh_canon.display());
    let math_path = lh_canon.join("macros/math.sql");
    let math_uri = format!("file://{}", math_path.display());
    let math_src = fs::read_to_string(&math_path).unwrap();

    let lsp_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{math_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
            JsonValue::String(math_src).to_json_string()
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/codeLens","params":{{"textDocument":{{"uri":"{math_uri}"}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lsp_payload.as_bytes())
        .expect("write lsp payload");
    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp failed: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_lens = false;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let arr = json
                .get("result")
                .and_then(JsonValue::as_array)
                .expect("codeLens array");
            assert_eq!(arr.len(), 1);
            let title = arr[0]
                .get("command")
                .and_then(|c| c.get("title"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            assert!(title.contains("Macro"), "unexpected title: {title}");
            assert!(title.contains("1 reference"), "unexpected title: {title}");
            found_lens = true;
        }
    }
    assert!(found_lens, "expected id=2 codeLens response");
}

#[test]
fn cli_databricks_transpile_impact_and_lsp_call_hierarchy() {
    let tmp = TempDir::new("karst_cli_4w_e2e");

    // 1. `karst transpile --from databricks --explain`
    let dbx_path = tmp.path().join("dbx_query.sql");
    fs::write(
        &dbx_path,
        "CREATE TABLE dbx_t (val LONG, payload VARIANT);\n\
         SELECT TRY_DIVIDE(rev, val), CONTAINS(p, '/api'), DATE_TRUNC('DAY', ts), a || b FROM dbx_t;\n",
    )
    .unwrap();
    let tr_out = run_karst(&[
        "transpile",
        dbx_path.to_str().unwrap(),
        "--from",
        "databricks",
        "--explain",
    ]);
    assert!(
        tr_out.status.success(),
        "transpile --from databricks failed: {}",
        stderr_str(&tr_out)
    );
    let tr_sql = stdout_str(&tr_out);
    assert!(tr_sql.contains("val BIGINT"));
    assert!(tr_sql.contains("payload JSON"));
    assert!(tr_sql.contains("IF(val = 0 OR val IS NULL, NULL, rev / val)"));
    assert!(tr_sql.contains("INSTR(p, '/api') > 0"));
    assert!(tr_sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(tr_sql.contains("CONCAT(a, b)"));

    // 2. `karst impact examples/lakehouse --changed macros/math.sql --json`
    let lh_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let imp_mac = run_karst(&[
        "impact",
        lh_dir.to_str().unwrap(),
        "--changed",
        "macros/math.sql",
        "--json",
    ]);
    assert!(
        imp_mac.status.success(),
        "impact --changed macros/math.sql failed: {}",
        stderr_str(&imp_mac)
    );
    let mac_json = parse_json(&stdout_str(&imp_mac)).expect("parse impact json");
    let direct_mac: Vec<&str> = mac_json
        .get("direct_models")
        .and_then(JsonValue::as_array)
        .expect("direct_models array")
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert!(
        direct_mac.contains(&"prod_ml.lakehouse.silver.orders"),
        "expected silver.orders in direct_models: {direct_mac:?}"
    );
    let downstream_mac: Vec<&str> = mac_json
        .get("downstream_models")
        .and_then(JsonValue::as_array)
        .expect("downstream_models array")
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert!(
        downstream_mac.contains(&"prod_ml.internal.gold.orders_daily_mv"),
        "expected gold.orders_daily_mv in downstream_models: {downstream_mac:?}"
    );
    let sel_exprs: Vec<&str> = mac_json
        .get("select_expressions")
        .and_then(JsonValue::as_array)
        .expect("select_expressions")
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert!(sel_exprs.contains(&"prod_ml.lakehouse.silver.orders+"));
    assert!(!mac_json
        .get("impacted_audits")
        .and_then(JsonValue::as_array)
        .expect("impacted_audits")
        .is_empty());
    assert!(!mac_json
        .get("impacted_tests")
        .and_then(JsonValue::as_array)
        .expect("impacted_tests")
        .is_empty());

    // 3. `karst impact examples/lakehouse --changed silver.orders --json`
    let imp_mod = run_karst(&[
        "impact",
        lh_dir.to_str().unwrap(),
        "--changed",
        "silver.orders",
        "--json",
    ]);
    assert!(
        imp_mod.status.success(),
        "impact --changed silver.orders failed: {}",
        stderr_str(&imp_mod)
    );
    let mod_json = parse_json(&stdout_str(&imp_mod)).unwrap();
    let all_mod: Vec<&str> = mod_json
        .get("all_impacted_models")
        .and_then(JsonValue::as_array)
        .expect("all_impacted_models")
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert!(all_mod.contains(&"prod_ml.lakehouse.silver.orders"));
    assert!(all_mod.contains(&"prod_ml.internal.gold.orders_daily_mv"));

    // 4. `karst lsp` `textDocument/prepareCallHierarchy` + `callHierarchy/incomingCalls`
    let lh_canon = fs::canonicalize(&lh_dir).unwrap();
    let root_uri = format!("file://{}", lh_canon.display());
    let silver_path = lh_canon.join("models/silver_orders.sql");
    let silver_uri = format!("file://{}", silver_path.display());
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    // First send initialize + didOpen + prepareCallHierarchy to get the item
    let prep_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{silver_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
            JsonValue::String(silver_src).to_json_string()
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/prepareCallHierarchy","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":2,"character":10}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prep_payload.as_bytes())
        .expect("write prep lsp payload");
    let prep_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        prep_out.status.success(),
        "karst lsp prepareCallHierarchy failed: {}",
        stderr_str(&prep_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(prep_out.stdout));
    let mut prep_item_json: Option<String> = None;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let arr = json
                .get("result")
                .and_then(JsonValue::as_array)
                .expect("prepareCallHierarchy array");
            assert_eq!(arr.len(), 1);
            prep_item_json = Some(arr[0].to_json_string());
        }
    }
    let item_str = prep_item_json.expect("expected id=2 prepareCallHierarchy response");

    let inc_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"callHierarchy/incomingCalls","params":{{"item":{item_str}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
        ""
    );
    let mut child2 = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp 2");
    child2
        .stdin
        .take()
        .unwrap()
        .write_all(inc_payload.as_bytes())
        .expect("write inc lsp payload");
    let inc_out = child2.wait_with_output().expect("wait karst lsp 2");
    assert!(
        inc_out.status.success(),
        "karst lsp incomingCalls failed: {}",
        stderr_str(&inc_out)
    );
    let mut reader2 = std::io::BufReader::new(std::io::Cursor::new(inc_out.stdout));
    let mut found_caller = false;
    while let Some(msg) = read_lsp_message(&mut reader2).expect("read lsp message 2") {
        let json = parse_json(&msg).expect("parse lsp json 2");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let arr = json
                .get("result")
                .and_then(JsonValue::as_array)
                .expect("incomingCalls array");
            if arr.iter().any(|c| {
                c.get("from")
                    .and_then(|f| f.get("name"))
                    .and_then(JsonValue::as_str)
                    == Some("prod_ml.internal.gold.orders_daily_mv")
            }) {
                found_caller = true;
            }
        }
    }
    assert!(
        found_caller,
        "expected prod_ml.internal.gold.orders_daily_mv in callHierarchy/incomingCalls"
    );
}

#[test]
fn cli_sqlite_transpile_lint_and_lsp_document_link() {
    let tmp = TempDir::new("karst_cli_4x_e2e");

    // 1. `karst transpile --from sqlite --explain`
    let sql_path = tmp.path().join("sqlite_query.sql");
    fs::write(
        &sql_path,
        "CREATE TABLE sq_t (id INTEGER, name TEXT);\n\
         SELECT IFNULL(name, 'x'), IIF(id > 0, 1, 0), TOTAL(id), STRFTIME('%Y-%m-%d', ts), DATETIME('now'), name || '_v1' FROM sq_t;\n",
    )
    .unwrap();
    let tr_out = run_karst(&[
        "transpile",
        sql_path.to_str().unwrap(),
        "--from",
        "sqlite",
        "--explain",
    ]);
    assert!(
        tr_out.status.success(),
        "transpile --from sqlite failed: {}",
        stderr_str(&tr_out)
    );
    let tr_sql = stdout_str(&tr_out);
    assert!(tr_sql.contains("id BIGINT"));
    assert!(tr_sql.contains("name STRING"));
    assert!(tr_sql.contains("COALESCE(name, 'x')"));
    assert!(tr_sql.contains("IF(id > 0, 1, 0)"));
    assert!(tr_sql.contains("COALESCE(SUM(id), 0)"));
    assert!(tr_sql.contains("DATE_FORMAT(ts, '%Y-%m-%d')"));
    assert!(tr_sql.contains("NOW()"));
    assert!(tr_sql.contains("CONCAT(name, '_v1')"));

    // 2. `karst lint examples/lakehouse --json` (non-strict passes with warnings)
    let lh_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let lint_ok = run_karst(&["lint", lh_dir.to_str().unwrap(), "--json"]);
    assert!(
        lint_ok.status.success(),
        "lint examples/lakehouse failed: stdout={} stderr={}",
        stdout_str(&lint_ok),
        stderr_str(&lint_ok)
    );
    let lint_json = parse_json(&stdout_str(&lint_ok)).expect("parse lint json");
    assert_eq!(
        lint_json.get("passed").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert!(
        lint_json
            .get("warning_count")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0)
            >= 2
    );

    // 3. `karst lint examples/lakehouse --strict --json` fails because warnings exist
    let lint_strict = run_karst(&["lint", lh_dir.to_str().unwrap(), "--strict", "--json"]);
    assert!(
        !lint_strict.status.success(),
        "expected lint --strict to fail on warnings"
    );
    let strict_json = parse_json(&stdout_str(&lint_strict)).unwrap();
    assert_eq!(
        strict_json.get("passed").and_then(JsonValue::as_bool),
        Some(false)
    );

    // 4. `karst lint` on a single temp `.sql` file with `SELECT *` -> K001
    let star_path = tmp.path().join("star.sql");
    fs::write(&star_path, "SELECT * FROM raw_t;\n").unwrap();
    let star_out = run_karst(&["lint", star_path.to_str().unwrap(), "--strict", "--json"]);
    assert!(!star_out.status.success());
    let star_json = parse_json(&stdout_str(&star_out)).unwrap();
    let star_diags = star_json
        .get("diagnostics")
        .and_then(JsonValue::as_array)
        .expect("diagnostics array");
    assert!(
        star_diags
            .iter()
            .any(|d| d.get("rule").and_then(JsonValue::as_str) == Some("K001")),
        "expected K001 diagnostic: {star_diags:?}"
    );

    // 5. `karst lsp` `textDocument/documentLink` on `examples/lakehouse/models/gold_orders_mv.sql`
    let lh_canon = fs::canonicalize(&lh_dir).unwrap();
    let root_uri = format!("file://{}", lh_canon.display());
    let gold_path = lh_canon.join("models/gold_orders_mv.sql");
    let gold_uri = format!("file://{}", gold_path.display());
    let gold_src = fs::read_to_string(&gold_path).unwrap();

    let lsp_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{gold_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
            JsonValue::String(gold_src).to_json_string()
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/documentLink","params":{{"textDocument":{{"uri":"{gold_uri}"}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lsp_payload.as_bytes())
        .expect("write lsp payload");
    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp failed: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_link = false;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let arr = json
                .get("result")
                .and_then(JsonValue::as_array)
                .expect("documentLink array");
            if arr.iter().any(|l| {
                l.get("target")
                    .and_then(JsonValue::as_str)
                    .is_some_and(|t| t.ends_with("models/silver_orders.sql"))
            }) {
                found_link = true;
            }
        }
    }
    assert!(
        found_link,
        "expected documentLink targeting models/silver_orders.sql"
    );
}

#[test]
fn cli_starrocks_transpile_stats_and_lsp_linked_editing() {
    let tmp = TempDir::new("karst_cli_4y_e2e");

    // 1. `karst transpile --from starrocks --explain`
    let sr_path = tmp.path().join("sr_query.sql");
    fs::write(
        &sr_path,
        "CREATE TABLE sr_t (id BIGINT(20), ok TINYINT(1));\n\
         SELECT ARRAY_LENGTH(tags), PARSE_JSON(raw), GET_JSON_STRING(meta, '$.k'), DATE_TRUNC('DAY', ts), DAYS_ADD(ts, 3), a || b FROM sr_t;\n",
    )
    .unwrap();
    let tr_out = run_karst(&[
        "transpile",
        sr_path.to_str().unwrap(),
        "--from",
        "starrocks",
        "--explain",
    ]);
    assert!(
        tr_out.status.success(),
        "transpile --from starrocks failed: {}",
        stderr_str(&tr_out)
    );
    let tr_sql = stdout_str(&tr_out);
    assert!(tr_sql.contains("id BIGINT"));
    assert!(tr_sql.contains("ok BOOLEAN"));
    assert!(tr_sql.contains("ARRAY_SIZE(tags)"));
    assert!(tr_sql.contains("JSON_PARSE(raw)"));
    assert!(tr_sql.contains("JSON_EXTRACT_STRING(meta, '$.k')"));
    assert!(tr_sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(tr_sql.contains("DATE_ADD(ts, INTERVAL 3 DAY)"));
    assert!(tr_sql.contains("CONCAT(a, b)"));

    // 2. `karst stats examples/lakehouse --json`
    let lh_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let stats_out = run_karst(&["stats", lh_dir.to_str().unwrap(), "--json"]);
    assert!(
        stats_out.status.success(),
        "stats examples/lakehouse failed: stdout={} stderr={}",
        stdout_str(&stats_out),
        stderr_str(&stats_out)
    );
    let stats_json = parse_json(&stdout_str(&stats_out)).expect("parse stats json");
    assert_eq!(
        stats_json.get("model_count").and_then(JsonValue::as_i64),
        Some(3)
    );
    assert_eq!(
        stats_json.get("macro_count").and_then(JsonValue::as_i64),
        Some(1)
    );
    assert_eq!(
        stats_json
            .get("custom_audit_count")
            .and_then(JsonValue::as_i64),
        Some(1)
    );
    let dag = stats_json.get("dag").expect("stats dag");
    assert_eq!(dag.get("edges").and_then(JsonValue::as_i64), Some(1));
    assert_eq!(dag.get("max_depth").and_then(JsonValue::as_i64), Some(2));
    let cov = stats_json.get("coverage").expect("stats coverage");
    assert_eq!(
        cov.get("models_with_audits").and_then(JsonValue::as_i64),
        Some(1)
    );

    // 3. `karst lsp` `textDocument/linkedEditingRange` on `examples/lakehouse/macros/math.sql`
    let lh_canon = fs::canonicalize(&lh_dir).unwrap();
    let root_uri = format!("file://{}", lh_canon.display());
    let math_path = lh_canon.join("macros/math.sql");
    let math_uri = format!("file://{}", math_path.display());
    let math_src = fs::read_to_string(&math_path).unwrap();
    let math_line1 = math_src.lines().nth(1).unwrap();
    let col_den = math_line1.find("den").unwrap() + 1;

    let lsp_payload = format!(
        "{}{}{}{}{}",
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{math_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
            JsonValue::String(math_src).to_json_string()
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/linkedEditingRange","params":{{"textDocument":{{"uri":"{math_uri}"}},"position":{{"line":1,"character":{col_den}}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lsp_payload.as_bytes())
        .expect("write lsp payload");
    let lsp_out = child.wait_with_output().expect("wait karst lsp");
    assert!(
        lsp_out.status.success(),
        "karst lsp failed: {}",
        stderr_str(&lsp_out)
    );
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_linked = false;
    while let Some(msg) = read_lsp_message(&mut reader).expect("read lsp message") {
        let json = parse_json(&msg).expect("parse lsp json");
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let ranges = json
                .get("result")
                .and_then(|r| r.get("ranges"))
                .and_then(JsonValue::as_array)
                .expect("linkedEditingRange ranges");
            assert_eq!(ranges.len(), 4, "expected 4 ranges for den: {ranges:?}");
            found_linked = true;
        }
    }
    assert!(found_linked, "expected id=2 linkedEditingRange response");
}

#[test]
fn cli_phase5a_template_vars_offline_ddl_catalog_sync_and_doris_policy_lint() {
    let tmp = TempDir::new("karst_phase5a");
    let ddl_dir = tmp.path().join("migrations");
    fs::create_dir_all(&ddl_dir).unwrap();

    let templated_sql = ddl_dir.join("20261201_consents.sql");
    fs::write(
        &templated_sql,
        r#"
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.part2_consents (
  id VARCHAR(64) NOT NULL,
  embedding ARRAY<FLOAT> NOT NULL,
  INDEX idx_vec (embedding) USING ANN PROPERTIES ("index_type" = "hnsw", "metric_type" = "cosine", "dim" = "1536")
) ENGINE=OLAP
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS ${TENANT_BUCKETS}
PROPERTIES ("replication_num" = "3");

CREATE TABLE iceberg.tenant_${TENANT_SLUG}.audit_log (
  id STRING NOT NULL,
  detail STRING NULL
)
PARTITION BY (days(id));
"#,
    )
    .unwrap();

    // 1. `karst parse <file>` without and with `--var`
    let parse_raw = run_karst(&["parse", templated_sql.to_str().unwrap()]);
    assert!(
        parse_raw.status.success(),
        "raw template parse failed: stderr={}",
        stderr_str(&parse_raw)
    );
    let parse_vars = run_karst(&[
        "parse",
        templated_sql.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--var",
        "TENANT_BUCKETS=8",
    ]);
    assert!(
        parse_vars.status.success(),
        "interpolated parse failed: stderr={}",
        stderr_str(&parse_vars)
    );
    assert!(stdout_str(&parse_vars).contains("tenant_acme"));

    // 2. `karst catalog-sync --ddl-dir <dir> --var ... --out <catalog.toml>`
    let cat_out = tmp.path().join("catalog.toml");
    let sync_out = run_karst(&[
        "catalog-sync",
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--var",
        "TENANT_BUCKETS=8",
        "--out",
        cat_out.to_str().unwrap(),
    ]);
    assert!(
        sync_out.status.success(),
        "catalog-sync --ddl-dir failed: stderr={}",
        stderr_str(&sync_out)
    );
    let cat_toml = fs::read_to_string(&cat_out).unwrap();
    assert!(cat_toml.contains("internal.tenant_acme.part2_consents"));
    assert!(cat_toml.contains("iceberg.tenant_acme.audit_log"));
    assert!(cat_toml.contains("storage = \"iceberg\""));

    // 3. `karst lint --doris-policy --json` passes on compliant dir, flags K007 on JSONB / ARRAY<VARIANT>
    let lint_clean = run_karst(&[
        "lint",
        ddl_dir.to_str().unwrap(),
        "--doris-policy",
        "--json",
    ]);
    assert!(
        lint_clean.status.success(),
        "expected compliant dir lint to pass: stdout={} stderr={}",
        stdout_str(&lint_clean),
        stderr_str(&lint_clean)
    );

    let bad_sql = tmp.path().join("bad_types.sql");
    fs::write(
        &bad_sql,
        r#"
CREATE TABLE internal.bronze.bad_events (
  id BIGINT NOT NULL,
  raw_json JSONB NULL,
  variants ARRAY<VARIANT> NULL
) ENGINE=OLAP
DUPLICATE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS 4;
"#,
    )
    .unwrap();
    let lint_bad = run_karst(&[
        "lint",
        bad_sql.to_str().unwrap(),
        "--doris-policy",
        "--json",
    ]);
    assert!(
        !lint_bad.status.success(),
        "expected K007 forbidden-type error on JSONB / ARRAY<VARIANT>"
    );
    let bad_json = parse_json(&stdout_str(&lint_bad)).expect("parse lint json");
    assert_eq!(
        bad_json.get("error_count").and_then(JsonValue::as_i64),
        Some(2)
    );
    let diags = bad_json
        .get("diagnostics")
        .and_then(JsonValue::as_array)
        .expect("diagnostics array");
    assert!(diags
        .iter()
        .all(|d| d.get("rule").and_then(JsonValue::as_str) == Some("K007")));
}

#[test]
fn cli_phase5b_multitenant_vars_lifecycle_and_iceberg_detection() {
    let tmp = TempDir::new("karst_phase5b");
    let mt_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/multi_tenant");
    let ddl_dir = mt_dir.join("ddl");

    // 1. Offline catalog-sync detects `azra_lake` Iceberg vs `internal` Doris
    let cat_out = tmp.path().join("catalog.toml");
    let sync_out = run_karst(&[
        "catalog-sync",
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--var",
        "TENANT_BUCKETS=16",
        "--out",
        cat_out.to_str().unwrap(),
    ]);
    assert!(
        sync_out.status.success(),
        "catalog-sync failed: stderr={}",
        stderr_str(&sync_out)
    );
    let cat_toml = fs::read_to_string(&cat_out).unwrap();
    assert!(cat_toml.contains("name = \"azra_lake.tenant_acme.patients\"\nstorage = \"iceberg\""));
    assert!(
        cat_toml.contains("name = \"internal.tenant_acme.patients\"\nstorage = \"doris_internal\"")
    );

    // 2. `karst validate` with `--var`
    let val_out = run_karst(&[
        "validate",
        mt_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--json",
    ]);
    assert!(
        val_out.status.success(),
        "validate failed: stdout={} stderr={}",
        stdout_str(&val_out),
        stderr_str(&val_out)
    );
    let val_json = parse_json(&stdout_str(&val_out)).unwrap();
    assert_eq!(val_json.get("ok").and_then(JsonValue::as_bool), Some(true));

    // 3. `karst plan --env prod --var TENANT_SLUG=acme --json`
    let plan_out = run_karst(&[
        "plan",
        mt_dir.to_str().unwrap(),
        "--env",
        "prod",
        "--var",
        "TENANT_SLUG=acme",
        "--json",
    ]);
    assert!(
        plan_out.status.success(),
        "plan failed: stdout={} stderr={}",
        stdout_str(&plan_out),
        stderr_str(&plan_out)
    );
    assert!(stdout_str(&plan_out).contains("internal.tenant_acme.silver_patients"));

    // 4. `karst render --env prod --var TENANT_SLUG=acme` uses `[environments.prod.vars]` BUCKETS=32
    let render_out = run_karst(&[
        "render",
        mt_dir.to_str().unwrap(),
        "--env",
        "prod",
        "--var",
        "TENANT_SLUG=acme",
    ]);
    assert!(
        render_out.status.success(),
        "render failed: stderr={}",
        stderr_str(&render_out)
    );
    let rendered = stdout_str(&render_out);
    assert!(rendered.contains("tenant_acme"));
    assert!(rendered.contains("BUCKETS 32"));

    // 5. `karst ci-check` passes cleanly with `--var` overrides
    let ci_out = run_karst(&[
        "ci-check",
        mt_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--var",
        "TENANT_BUCKETS=16",
        "--json",
    ]);
    assert!(
        ci_out.status.success(),
        "ci-check failed: stdout={} stderr={}",
        stdout_str(&ci_out),
        stderr_str(&ci_out)
    );
    let ci_json = parse_json(&stdout_str(&ci_out)).unwrap();
    assert_eq!(
        ci_json.get("passed").and_then(JsonValue::as_bool),
        Some(true)
    );
}

#[test]
fn cli_phase5c_multidir_catalog_sync_var_audit_test_and_lsp_hover() {
    let tmp = TempDir::new("karst_phase5c");
    let dir1 = tmp.path().join("platform_ddl");
    let dir2 = tmp.path().join("tenant_ddl");
    fs::create_dir_all(&dir1).unwrap();
    fs::create_dir_all(&dir2).unwrap();

    fs::write(
        dir1.join("shared.sql"),
        r#"
CREATE TABLE internal.platform.lookup_codes (
  code VARCHAR(32) NOT NULL
) ENGINE=OLAP
DUPLICATE KEY(code)
DISTRIBUTED BY HASH(code) BUCKETS 4;
"#,
    )
    .unwrap();
    fs::write(
        dir2.join("events.sql"),
        r#"
CREATE TABLE azra_lake.tenant_${TENANT_SLUG}.events (
  id VARCHAR(64) NOT NULL
) PROPERTIES ("compression_codec" = "zstd");
"#,
    )
    .unwrap();

    // 1. Repeatable `--ddl-dir` merges tables from both directories
    let cat_out = tmp.path().join("merged_catalog.toml");
    let sync_out = run_karst(&[
        "catalog-sync",
        "--ddl-dir",
        dir1.to_str().unwrap(),
        "--ddl-dir",
        dir2.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--var",
        "TENANT_BUCKETS=8",
        "--out",
        cat_out.to_str().unwrap(),
    ]);
    assert!(
        sync_out.status.success(),
        "multi-dir catalog-sync failed: stderr={}",
        stderr_str(&sync_out)
    );
    let cat_toml = fs::read_to_string(&cat_out).unwrap();
    assert!(cat_toml.contains("internal.platform.lookup_codes"));
    assert!(cat_toml.contains("azra_lake.tenant_acme.events"));
    assert!(cat_toml.contains("storage = \"iceberg\""));

    // 2. `karst audit` and `karst test` with `--var TENANT_SLUG=acme`
    let mt_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/multi_tenant");
    let audit_out = run_karst(&[
        "audit",
        mt_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--render-only",
        "--json",
    ]);
    assert!(
        audit_out.status.success(),
        "audit --var failed: stdout={} stderr={}",
        stdout_str(&audit_out),
        stderr_str(&audit_out)
    );
    let audit_stdout = stdout_str(&audit_out);
    assert!(
        audit_stdout.contains("internal.tenant_acme.silver_patients"),
        "got {audit_stdout}"
    );

    let test_out = run_karst(&[
        "test",
        mt_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--render-only",
    ]);
    assert!(
        test_out.status.success(),
        "test --var failed: stderr={}",
        stderr_str(&test_out)
    );

    // 3. `karst lsp` stdio hover on `${TENANT_SLUG}` in `examples/multi_tenant/models/silver_patients.sql`
    let mt_canon = fs::canonicalize(&mt_dir).unwrap();
    let root_uri = format!("file://{}", mt_canon.display());
    let silver_path = mt_canon.join("models/silver_patients.sql");
    let silver_uri = format!("file://{}", silver_path.display());
    let silver_src = fs::read_to_string(&silver_path).unwrap();
    let line_idx = silver_src
        .lines()
        .position(|l| l.contains("${TENANT_SLUG}"))
        .unwrap();
    let col = silver_src
        .lines()
        .nth(line_idx)
        .unwrap()
        .find("${TENANT_SLUG}")
        .unwrap()
        + 3;

    let payload = format!(
        "{}{}{}{}{}",
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{silver_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
            JsonValue::String(silver_src).to_json_string()
        )),
        frame_lsp(&format!(
            r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/hover","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":{line_idx},"character":{col}}}}}}}"#
        )),
        frame_lsp(r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#),
        frame_lsp(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#),
    );
    let mut child = Command::new(karst_bin())
        .arg("lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn karst lsp");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let lsp_out = child.wait_with_output().unwrap();
    assert!(lsp_out.status.success());
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(lsp_out.stdout));
    let mut found_hover = false;
    while let Some(msg) = read_lsp_message(&mut reader).unwrap() {
        let json = parse_json(&msg).unwrap();
        if json.get("id").and_then(JsonValue::as_i64) == Some(2) {
            let val = json
                .get("result")
                .and_then(|r| r.get("contents"))
                .and_then(|c| c.get("value"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            assert!(val.contains("demo"), "expected var hover value, got {val}");
            found_hover = true;
        }
    }
    assert!(found_hover, "expected id=2 hover response");
}

#[test]
fn cli_phase5d_admin_ddl_and_templated_unit_test_render() {
    let tmp = TempDir::new("karst_phase5d");
    let ddl_dir = tmp.path().join("admin_and_tables");
    fs::create_dir_all(&ddl_dir).unwrap();

    fs::write(
        ddl_dir.join("01_admin.sql"),
        r#"
CREATE WORKLOAD GROUP IF NOT EXISTS etl_ingest PROPERTIES ("max_cpu_percent" = "30");
CREATE DATABASE IF NOT EXISTS azra_lake.terminology;
CREATE USER IF NOT EXISTS 'atc_ingest'@'%' IDENTIFIED BY '${INGEST_PW}';
GRANT SELECT_PRIV, LOAD_PRIV ON azra_lake.terminology.atc_codes TO 'atc_ingest'@'%';
SET PROPERTY FOR 'atc_ingest' 'default_workload_group' = 'etl_ingest';
"#,
    )
    .unwrap();
    fs::write(
        ddl_dir.join("02_tables.sql"),
        r#"
CREATE TABLE IF NOT EXISTS azra_lake.terminology.atc_codes (
  code VARCHAR(16) NOT NULL,
  name VARCHAR(512) NULL
);
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.notes (
  id VARCHAR(64) NOT NULL
) ENGINE=OLAP
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS ${TENANT_BUCKETS};
ALTER TABLE internal.tenant_${TENANT_SLUG}.notes ADD COLUMN body STRING NULL;
"#,
    )
    .unwrap();

    // 1. Offline catalog-sync succeeds on files mixing cluster/admin DDL + CREATE TABLE + ALTER
    let cat_out = tmp.path().join("catalog.toml");
    let sync_out = run_karst(&[
        "catalog-sync",
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--var",
        "INGEST_PW=secret",
        "--var",
        "TENANT_SLUG=acme",
        "--var",
        "TENANT_BUCKETS=8",
        "--out",
        cat_out.to_str().unwrap(),
    ]);
    assert!(
        sync_out.status.success(),
        "catalog-sync with admin DDL failed: stderr={}",
        stderr_str(&sync_out)
    );
    let cat_toml = fs::read_to_string(&cat_out).unwrap();
    assert!(cat_toml.contains("azra_lake.terminology.atc_codes"));
    assert!(cat_toml.contains("internal.tenant_acme.notes"));

    // 2. `karst test examples/multi_tenant --var TENANT_SLUG=acme --render-only` renders CTE test
    let mt_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/multi_tenant");
    let test_out = run_karst(&[
        "test",
        mt_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--render-only",
    ]);
    assert!(
        test_out.status.success(),
        "templated unit test render failed: stderr={}",
        stderr_str(&test_out)
    );
    let test_sql = stdout_str(&test_out);
    assert!(
        test_sql.contains("internal.tenant_acme.silver_patients"),
        "got {test_sql}"
    );
    assert!(
        test_sql.contains("internal_tenant_acme_patients"),
        "got {test_sql}"
    );
    assert!(test_sql.contains("MRN-001"), "got {test_sql}");
}

#[test]
fn cli_phase5e_unified_ddl_atlas_proto_catalog_sync() {
    let tmp = TempDir::new("karst_phase5e");
    let ddl_dir = tmp.path().join("ddl");
    let hcl_dir = tmp.path().join("hcl");
    let proto_dir = tmp.path().join("proto");
    let proj_dir = tmp.path().join("proj");
    fs::create_dir_all(&ddl_dir).unwrap();
    fs::create_dir_all(&hcl_dir).unwrap();
    fs::create_dir_all(&proto_dir).unwrap();
    fs::create_dir_all(proj_dir.join("models")).unwrap();

    fs::write(
        ddl_dir.join("01_rollup.sql"),
        r#"
CREATE EXTERNAL CATALOG IF NOT EXISTS azra_lake PROPERTIES ("type" = "iceberg");
CREATE TABLE IF NOT EXISTS azra_lake.terminology.icd10_codes (
  code VARCHAR(32) NOT NULL,
  description VARCHAR(512) NULL
);
UPDATE azra_lake.terminology.icd10_codes SET description = 'x' WHERE code NOT LIKE 'Z%';
"#,
    )
    .unwrap();

    fs::write(
        hcl_dir.join("schema.hcl"),
        r#"
schema "tenant" {}
table "tenantservice__entitlements" {
  schema = schema.tenant
  column "singleton" {
    type = boolean
    null = false
  }
  column "tier" {
    type = text
    null = false
  }
}
"#,
    )
    .unwrap();

    fs::write(
        proto_dir.join("patient_notes.proto"),
        r#"
syntax = "proto3";
package azra.clinical.v1;

message PatientNoteRecord {
  option (azra.common.v1.table_meta) = {
    table_name: "patient_notes"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT
    sync_tier: LAKEHOUSE_SYNC_TIER_WHOLE_TABLE
    writer_service: "hl7-ingest-worker"
  };
  string patient_id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
    nullable: false
  }];
  string primary_icd10_code = 2 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(32)"
    iceberg_type: "STRING"
  }];
}
"#,
    )
    .unwrap();

    let catalog_path = proj_dir.join("catalog.toml");
    let sync_out = run_karst(&[
        "catalog-sync",
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--atlas-hcl-dir",
        hcl_dir.to_str().unwrap(),
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--out",
        catalog_path.to_str().unwrap(),
    ]);
    assert!(
        sync_out.status.success(),
        "unified catalog-sync failed: stderr={}",
        stderr_str(&sync_out)
    );

    let catalog_toml = fs::read_to_string(&catalog_path).unwrap();
    assert!(catalog_toml.contains("storage = \"doris_internal\""));
    assert!(catalog_toml.contains("storage = \"iceberg\""));
    assert!(catalog_toml.contains("storage = \"jdbc\""));
    assert!(catalog_toml.contains("azra_lake.terminology.icd10_codes"));
    assert!(catalog_toml.contains("internal.tenant_acme.patient_notes"));
    assert!(catalog_toml.contains("clinical_oltp.tenant_acme.tenantservice__entitlements"));

    fs::write(
        proj_dir.join("karst.toml"),
        r#"
name = "unified_azra"
default_catalog = "internal"
catalog_file = "catalog.toml"

[vars]
TENANT_SLUG = "acme"
TENANT_BUCKETS = "8"
"#,
    )
    .unwrap();

    fs::write(
        proj_dir.join("models/patient_notes_enriched.ksql"),
        r#"
MODEL (
  name internal.tenant_${TENANT_SLUG}.patient_notes_enriched,
  kind FULL,
  storage DORIS (
    key DUPLICATE (patient_id),
    distributed_by HASH(patient_id) BUCKETS ${TENANT_BUCKETS}
  )
);

SELECT
  n.patient_id,
  i.description AS icd_desc,
  e.tier AS entitlement_tier
FROM internal.tenant_${TENANT_SLUG}.patient_notes AS n
LEFT JOIN azra_lake.terminology.icd10_codes AS i
  ON n.primary_icd10_code = i.code
CROSS JOIN clinical_oltp.tenant_${TENANT_SLUG}.tenantservice__entitlements AS e;
"#,
    )
    .unwrap();

    let val_out = run_karst(&["validate", proj_dir.to_str().unwrap(), "--json"]);
    assert!(
        val_out.status.success(),
        "karst validate across doris+iceberg+jdbc failed: stderr={}\nstdout={}",
        stderr_str(&val_out),
        stdout_str(&val_out)
    );
}

#[test]
fn cli_phase5f_contract_drift_proto_vs_ddl_and_model_vs_contract() {
    let tmp = TempDir::new("karst_phase5f_drift");
    let proto_dir = tmp.path().join("proto");
    let ddl_clean = tmp.path().join("ddl_clean");
    let ddl_drifted = tmp.path().join("ddl_drifted");
    let proj_dir = tmp.path().join("proj");
    fs::create_dir_all(&proto_dir).unwrap();
    fs::create_dir_all(&ddl_clean).unwrap();
    fs::create_dir_all(&ddl_drifted).unwrap();
    fs::create_dir_all(proj_dir.join("models")).unwrap();

    fs::write(
        proto_dir.join("records.proto"),
        r#"
syntax = "proto3";
package azra.clinical.v1;

message PatientScoreRecord {
  option (azra.common.v1.table_meta) = {
    table_name: "patient_scores"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT
    sync_tier: LAKEHOUSE_SYNC_TIER_WHOLE_TABLE
  };
  string patient_id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
    nullable: false
  }];
  int32 score = 2 [(azra.common.v1.column_meta) = {
    doris_type: "INT"
    iceberg_type: "INT"
    nullable: false
  }];
}
"#,
    )
    .unwrap();

    fs::write(
        ddl_clean.join("01_patient_scores.sql"),
        r#"
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.patient_scores (
  patient_id VARCHAR(64) NOT NULL,
  score INT NOT NULL
) ENGINE=OLAP
UNIQUE KEY(patient_id)
DISTRIBUTED BY HASH(patient_id) BUCKETS 8;

CREATE TABLE IF NOT EXISTS azra_lake.tenant_${TENANT_SLUG}.patient_scores (
  patient_id STRING NOT NULL,
  score INT NOT NULL
);
"#,
    )
    .unwrap();

    // 1. Clean `--proto-dir` vs `--ddl-dir --json` exits 0 and matches both catalogs
    let clean_out = run_karst(&[
        "drift",
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--ddl-dir",
        ddl_clean.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--json",
    ]);
    assert!(
        clean_out.status.success(),
        "clean contract drift failed: stderr={}\nstdout={}",
        stderr_str(&clean_out),
        stdout_str(&clean_out)
    );
    let clean_json = parse_json(&stdout_str(&clean_out)).expect("clean drift json");
    assert_eq!(
        clean_json.get("matched_tables").and_then(JsonValue::as_i64),
        Some(2)
    );
    assert_eq!(
        clean_json.get("is_clean").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        clean_json
            .get("has_breaking_drift")
            .and_then(JsonValue::as_bool),
        Some(false)
    );

    // 2. Drifted `--proto-dir` vs `--ddl-dir --json` exits 1 and surfaces type & column diff
    fs::write(
        ddl_drifted.join("01_patient_scores.sql"),
        r#"
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.patient_scores (
  patient_id VARCHAR(64) NOT NULL
) ENGINE=OLAP
UNIQUE KEY(patient_id)
DISTRIBUTED BY HASH(patient_id) BUCKETS 8;

CREATE TABLE IF NOT EXISTS azra_lake.tenant_${TENANT_SLUG}.patient_scores (
  patient_id BIGINT NOT NULL,
  score DOUBLE NOT NULL
);
"#,
    )
    .unwrap();

    let drifted_out = run_karst(&[
        "drift",
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--ddl-dir",
        ddl_drifted.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=acme",
        "--json",
    ]);
    assert!(
        !drifted_out.status.success(),
        "drifted contract should exit non-zero"
    );
    let drifted_json = parse_json(&stdout_str(&drifted_out)).expect("drifted json");
    assert_eq!(
        drifted_json
            .get("has_breaking_drift")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    let diffs = drifted_json
        .get("table_diffs")
        .and_then(JsonValue::as_array)
        .expect("table_diffs array");
    assert_eq!(diffs.len(), 2);

    // 3. Project model vs `--proto-dir --json`
    fs::write(
        proj_dir.join("karst.toml"),
        r#"
name = "contract_proj"
default_catalog = "internal"

[vars]
TENANT_SLUG = "acme"
"#,
    )
    .unwrap();
    fs::write(
        proj_dir.join("models/patient_scores.sql"),
        r#"
MODEL (
  name internal.tenant_${TENANT_SLUG}.patient_scores,
  kind FULL,
  storage DORIS (
    key UNIQUE (patient_id),
    distributed_by HASH(patient_id) BUCKETS 8
  )
);

SELECT
  CAST('p1' AS VARCHAR(64)) AS patient_id,
  CAST(42 AS INT) AS score;
"#,
    )
    .unwrap();

    let model_out = run_karst(&[
        "drift",
        proj_dir.to_str().unwrap(),
        "--model",
        "patient_scores",
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--strict",
        "--json",
    ]);
    assert!(
        model_out.status.success(),
        "model vs proto drift failed: stderr={}\nstdout={}",
        stderr_str(&model_out),
        stdout_str(&model_out)
    );
    let model_json = parse_json(&stdout_str(&model_out)).expect("model drift json");
    assert_eq!(
        model_json.get("matched_tables").and_then(JsonValue::as_i64),
        Some(1)
    );

    // 4. Existing Mode A `--live-ddl --json`
    let live_ddl = tmp.path().join("live.sql");
    fs::write(
        &live_ddl,
        r#"
CREATE TABLE internal.tenant_acme.patient_scores (
  patient_id VARCHAR(64) NOT NULL,
  score INT NULL
) ENGINE=OLAP
UNIQUE KEY(patient_id)
DISTRIBUTED BY HASH(patient_id) BUCKETS 8;
"#,
    )
    .unwrap();
    let live_out = run_karst(&[
        "drift",
        proj_dir.to_str().unwrap(),
        "--model",
        "patient_scores",
        "--live-ddl",
        live_ddl.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        live_out.status.success(),
        "live-ddl json drift failed: stderr={}\nstdout={}",
        stderr_str(&live_out),
        stdout_str(&live_out)
    );
    let live_json = parse_json(&stdout_str(&live_out)).expect("live drift json");
    assert_eq!(
        live_json.get("status").and_then(JsonValue::as_str),
        Some("no_drift")
    );
}

#[test]
fn cli_version_and_stdout_help_contracts() {
    for flag in ["--version", "-V", "version"] {
        let out = run_karst(&[flag]);
        assert!(
            out.status.success(),
            "`karst {flag}` should succeed, stderr={}",
            stderr_str(&out)
        );
        assert_eq!(
            stdout_str(&out).trim(),
            concat!("karst ", env!("CARGO_PKG_VERSION"))
        );
        assert!(
            stderr_str(&out).is_empty(),
            "`karst {flag}` must not write to stderr"
        );
    }

    for flag in ["--help", "-h", "help"] {
        let out = run_karst(&[flag]);
        assert!(
            out.status.success(),
            "`karst {flag}` should succeed, stderr={}",
            stderr_str(&out)
        );
        assert!(
            stdout_str(&out).contains("USAGE:"),
            "`karst {flag}` must print USAGE to stdout"
        );
        assert!(
            stdout_str(&out).contains("--ignore-tables"),
            "`karst {flag}` usage must document --ignore-tables"
        );
        assert!(
            stderr_str(&out).is_empty(),
            "`karst {flag}` must not write USAGE to stderr"
        );
    }

    let missing = run_karst(&["parse"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(
        stderr_str(&missing).contains("missing path argument")
            && stderr_str(&missing).contains("USAGE:"),
        "missing path should print error + USAGE to stderr"
    );

    let bad = run_karst(&["nonexistent-subcmd", "Cargo.toml"]);
    assert_eq!(bad.status.code(), Some(2));
    assert!(
        stderr_str(&bad).contains("unknown subcommand") && stderr_str(&bad).contains("USAGE:"),
        "unknown subcommand should print error + USAGE to stderr"
    );
}

#[test]
fn cli_drift_ignore_tables_filters_drifted_and_extra_tables() {
    let tmp = TempDir::new("karst_cli_drift_ignore");
    let proto_dir = tmp.path().join("proto");
    let ddl_dir = tmp.path().join("ddl");
    fs::create_dir_all(&proto_dir).unwrap();
    fs::create_dir_all(&ddl_dir).unwrap();

    fs::write(
        proto_dir.join("records.proto"),
        r#"
syntax = "proto3";
package azra.clinical.v1;

message CleanEvent {
  option (azra.common.v1.table_meta) = {
    table_name: "clean_events"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT
    unique_key_columns: ["id"]
  };
  string id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    nullable: false
  }];
}

message DriftedCohort {
  option (azra.common.v1.table_meta) = {
    table_name: "cohort_assessments"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT
    unique_key_columns: ["id"]
  };
  string id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    nullable: false
  }];
  int32 old_metric = 2 [(azra.common.v1.column_meta) = {
    doris_type: "INT"
  }];
}
"#,
    )
    .unwrap();

    fs::write(
        ddl_dir.join("01_tables.sql"),
        r#"
CREATE TABLE internal.tenant_${TENANT_SLUG}.clean_events (
  id VARCHAR(64) NOT NULL
) ENGINE=OLAP
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS 4;

CREATE TABLE azra_lake.tenant_${TENANT_SLUG}.clean_events (
  id STRING NOT NULL
);

CREATE TABLE internal.tenant_${TENANT_SLUG}.cohort_assessments (
  id VARCHAR(64) NOT NULL,
  renamed_metric INT NULL
) ENGINE=OLAP
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS 4;

CREATE TABLE internal.tenant_${TENANT_SLUG}.scratch_extra (
  id VARCHAR(64) NOT NULL
) ENGINE=OLAP
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS 4;
"#,
    )
    .unwrap();

    // Without --ignore-tables -> fails with drift
    let unfiltered = run_karst(&[
        "drift",
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=demo",
        "--strict",
    ]);
    assert!(!unfiltered.status.success(), "unfiltered drift should fail");

    // Ignoring only cohort_* leaves scratch_extra -> still fails in --strict
    let partial = run_karst(&[
        "drift",
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=demo",
        "--ignore-tables",
        "cohort_*",
        "--strict",
    ]);
    assert!(
        !partial.status.success(),
        "partial ignore should still fail on unignored extra table"
    );
    assert!(stdout_str(&partial).contains("scratch_extra"));

    // Ignoring both with repeatable --ignore-tables -> passes cleanly
    let clean = run_karst(&[
        "drift",
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=demo",
        "--ignore-tables",
        "cohort_*",
        "--ignore-tables",
        "internal.tenant_demo.scratch_extra",
        "--strict",
    ]);
    assert!(
        clean.status.success(),
        "ignoring all drifted/extra tables should succeed: stdout={}\nstderr={}",
        stdout_str(&clean),
        stderr_str(&clean)
    );
    assert!(stdout_str(&clean).contains("NO_CONTRACT_DRIFT: 2 table(s) match contract cleanly"));
}

#[test]
fn cli_drift_replays_alter_table_add_column_migrations() {
    let tmp = TempDir::new("karst_cli_drift_alter_replay");
    let proto_dir = tmp.path().join("proto");
    let ddl_dir = tmp.path().join("ddl");
    fs::create_dir_all(&proto_dir).unwrap();
    fs::create_dir_all(&ddl_dir).unwrap();

    fs::write(
        proto_dir.join("patient.proto"),
        r#"syntax = "proto3";
package test.v1;

import "azra/common/v1/options.proto";

message PatientRow {
  option (azra.common.v1.table_meta) = {
    table_name: "patients"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT
  };

  string id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
  }];
  optional string origin_source_record_id = 2 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "VARCHAR(64)"
  }];
  string lifecycle_state = 3 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(32)"
    iceberg_type: "VARCHAR(32)"
  }];
}
"#,
    )
    .unwrap();

    fs::write(
        ddl_dir.join("20260101_baseline.sql"),
        r#"
CREATE TABLE internal.tenant_${TENANT_SLUG}.patients (
  id VARCHAR(64) NOT NULL
) ENGINE=OLAP
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS 4;

CREATE TABLE azra_lake.tenant_${TENANT_SLUG}.patients (
  id STRING NOT NULL
);
"#,
    )
    .unwrap();

    fs::write(
        ddl_dir.join("20260201_evolve.sql"),
        r#"
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients ADD COLUMN IF NOT EXISTS origin_source_record_id VARCHAR(64);
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients ADD COLUMN IF NOT EXISTS lifecycle_state VARCHAR(32) NOT NULL DEFAULT "PROVISIONAL";
ALTER TABLE azra_lake.tenant_${TENANT_SLUG}.patients ADD COLUMN IF NOT EXISTS origin_source_record_id VARCHAR(64);
ALTER TABLE azra_lake.tenant_${TENANT_SLUG}.patients ADD COLUMN IF NOT EXISTS lifecycle_state VARCHAR(32) NOT NULL;
"#,
    )
    .unwrap();

    let out = run_karst(&[
        "drift",
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=demo",
        "--strict",
    ]);
    assert!(
        out.status.success(),
        "drift after ALTER TABLE migration replay should pass cleanly: stdout={}\nstderr={}",
        stdout_str(&out),
        stderr_str(&out)
    );
    assert!(stdout_str(&out).contains("NO_CONTRACT_DRIFT: 2 table(s) match contract cleanly"));
}

#[test]
fn cli_validates_tls_auth_flags_and_stream_load_https_dry_run() {
    let dir = std::env::temp_dir().join(format!("karst_cli_tls_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let csv = dir.join("seed.csv");
    fs::write(&csv, "1,a\n").unwrap();

    // Invalid --tls-mode on stream-load fails with exit code 2
    let bad_sl = run_karst(&[
        "stream-load",
        csv.to_str().unwrap(),
        "--database",
        "silver",
        "--table",
        "events",
        "--tls-mode",
        "bogus",
        "--dry-run",
    ]);
    assert!(!bad_sl.status.success());
    assert!(stderr_str(&bad_sl).contains("invalid `--tls-mode`"));

    // Valid --tls-mode verify-full renders https:// URL in dry-run output
    let ok_sl = run_karst(&[
        "stream-load",
        csv.to_str().unwrap(),
        "--database",
        "silver",
        "--table",
        "events",
        "--fe-host",
        "doris-fe.internal",
        "--fe-port",
        "8430",
        "--tls-mode",
        "verify-full",
        "--token",
        "jwt_tok",
        "--dry-run",
    ]);
    assert!(ok_sl.status.success(), "{}", stderr_str(&ok_sl));
    assert!(stdout_str(&ok_sl)
        .contains("https://doris-fe.internal:8430/api/silver/events/_stream_load"));

    // Invalid --doris-tls and --doris-auth fail fast
    let bad_doris_tls = run_karst(&[
        "cancel-step",
        "--connection-id",
        "1",
        "--doris-tls",
        "invalid",
    ]);
    assert!(!bad_doris_tls.status.success());
    assert!(stderr_str(&bad_doris_tls).contains("invalid `--doris-tls`"));

    let bad_doris_auth = run_karst(&[
        "cancel-step",
        "--connection-id",
        "1",
        "--doris-auth",
        "bogus",
    ]);
    assert!(!bad_doris_auth.status.success());
    assert!(stderr_str(&bad_doris_auth).contains("invalid `--doris-auth`"));

    let bad_cat_tls = run_karst(&[
        "catalog-sync",
        "--gravitino",
        "https://grav.internal:8090",
        "--metalake",
        "ml",
        "--catalog",
        "cat",
        "--schema",
        "sch",
        "--tls-mode",
        "invalid",
    ]);
    assert!(!bad_cat_tls.status.success());
    assert!(stderr_str(&bad_cat_tls).contains("invalid `--tls-mode`"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_export_steps_emits_depends_on_exec_step_emits_events_and_cancel_by_tag_works() {
    let dir = std::env::temp_dir().join(format!("karst_cli_6b_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let exported = run_karst(&[
        "export-steps",
        lakehouse_dir().to_str().unwrap(),
        "--env",
        "dev",
        "--workflow-id",
        "wf-6b-test",
    ]);
    assert!(exported.status.success(), "{}", stderr_str(&exported));
    let exported_json = stdout_str(&exported);
    assert!(exported_json.contains("\"depends_on\""), "{exported_json}");
    assert!(
        exported_json.contains("\"concurrency_group\""),
        "{exported_json}"
    );

    let step_path = dir.join("step.json");
    fs::write(
        &step_path,
        r#"{
          "plan_id": "plan_6b",
          "workflow_id": "wf-6b-test",
          "env_name": "dev",
          "expected_env_epoch": 0,
          "step_id": "step_a",
          "step_kind": "RunFullRefresh",
          "model": "silver.orders",
          "task_queue": "karst-env-apply",
          "depends_on": [],
          "write_semantics": "full_replace",
          "retry_safe": true,
          "sql": "SELECT 1;"
        }"#,
    )
    .unwrap();

    let exec_out = run_karst(&[
        "exec-step",
        "--payload",
        step_path.to_str().unwrap(),
        "--emit-events",
        "--dry-run",
    ]);
    assert!(exec_out.status.success(), "{}", stderr_str(&exec_out));
    assert!(
        stderr_str(&exec_out).contains("KARST_EVENT {\"connection_id\":"),
        "stderr={}",
        stderr_str(&exec_out)
    );
    assert!(
        stderr_str(&exec_out).contains("\"event\":\"connected\""),
        "stderr={}",
        stderr_str(&exec_out)
    );

    let cancel_out = run_karst(&[
        "cancel-step",
        "--query-tag",
        "karst: wf=wf-6b-test step=step_a",
        "--dry-run",
    ]);
    assert!(cancel_out.status.success(), "{}", stderr_str(&cancel_out));
    assert!(stdout_str(&cancel_out).contains("Cancelled 0 matching query connection(s)"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_forward_only_effective_from_dev_preview_and_iceberg_wap_flags() {
    let tmp = TempDir::new("karst_cli_6c_test");
    let proj_dir = tmp.path().join("proj");
    fs::create_dir_all(proj_dir.join("models")).unwrap();
    fs::write(
        proj_dir.join("karst.toml"),
        "[project]\nname = \"fw_proj\"\ndefault_env = \"dev\"\n\n[defaults]\nmetalake = \"ml\"\ncatalog = \"lakehouse\"\n\n[environments.dev]\nvirtual_strategy = \"doris_view\"\n\n[environments.prod]\nvirtual_strategy = \"doris_view\"\n",
    )
    .unwrap();
    let model_path = proj_dir.join("models/events.sql");
    fs::write(
        &model_path,
        r#"
MODEL (
  name lakehouse.silver.events,
  kind INCREMENTAL_BY_TIME_RANGE (time_column ds, batch_size '1 DAY'),
  storage DORIS (
    key DUPLICATE (id),
    distributed_by HASH(id) BUCKETS 4
  )
);
SELECT CAST(id AS BIGINT) AS id, CAST(ds AS DATETIME) AS ds
FROM lakehouse.bronze.events_raw
WHERE ds >= @start_ts AND ds < @end_ts;
"#,
    )
    .unwrap();

    let state_db = tmp.path().join("state.db");
    let proj_str = proj_dir.to_str().unwrap();
    let state_str = state_db.to_str().unwrap();

    // 1. Initial apply for 2 days
    let apply_v1 = run_karst(&[
        "apply",
        proj_str,
        "--env",
        "dev",
        "--state",
        state_str,
        "--start",
        "2026-10-01 00:00:00",
        "--end",
        "2026-10-03 00:00:00",
        "--dry-run",
    ]);
    assert!(apply_v1.status.success(), "{}", stderr_str(&apply_v1));

    // 2. Non-immutable query change -> plan with --forward-only --dev-preview-intervals 1
    fs::write(
        &model_path,
        r#"
MODEL (
  name lakehouse.silver.events,
  kind INCREMENTAL_BY_TIME_RANGE (time_column ds, batch_size '1 DAY'),
  storage DORIS (
    key DUPLICATE (id),
    distributed_by HASH(id) BUCKETS 4
  )
);
SELECT CAST(id AS BIGINT) AS id, CAST(ds AS DATETIME) AS ds, 'v2' AS tag
FROM lakehouse.bronze.events_raw
WHERE ds >= @start_ts AND ds < @end_ts;
"#,
    )
    .unwrap();

    let plan_preview = run_karst(&[
        "plan",
        proj_str,
        "--env",
        "dev",
        "--state",
        state_str,
        "--start",
        "2026-10-01 00:00:00",
        "--end",
        "2026-10-06 00:00:00",
        "--forward-only",
        "--dev-preview-intervals",
        "1",
        "--json",
    ]);
    assert!(
        plan_preview.status.success(),
        "{}",
        stderr_str(&plan_preview)
    );
    let json = parse_json(&stdout_str(&plan_preview)).expect("plan json");
    let models = json.get("models").and_then(JsonValue::as_array).unwrap();
    assert_eq!(
        models[0].get("change_category").and_then(JsonValue::as_str),
        Some("forward_only")
    );
    assert!(models[0].get("parent_snapshot_id").is_some());

    let steps = json.get("steps").and_then(JsonValue::as_array).unwrap();
    assert!(
        !steps
            .iter()
            .any(|s| s.get("type").and_then(JsonValue::as_str) == Some("CreatePhysicalTable")),
        "expected physical table reuse, steps={steps:?}"
    );
    let batches: Vec<_> = steps
        .iter()
        .filter(|s| s.get("type").and_then(JsonValue::as_str) == Some("RunIntervalBatch"))
        .collect();
    assert_eq!(batches.len(), 1, "batches={batches:?}");
    assert_eq!(
        batches[0].get("start_ts").and_then(JsonValue::as_str),
        Some("2026-10-05 00:00:00")
    );

    // 3. Plan with --effective-from clamps start range to 2026-10-05
    let plan_eff = run_karst(&[
        "plan",
        proj_str,
        "--env",
        "prod",
        "--state",
        state_str,
        "--start",
        "2026-10-01 00:00:00",
        "--end",
        "2026-10-06 00:00:00",
        "--forward-only",
        "--effective-from",
        "2026-10-05 00:00:00",
        "--strategy",
        "iceberg_wap",
        "--json",
    ]);
    assert!(plan_eff.status.success(), "{}", stderr_str(&plan_eff));
    let eff_json = parse_json(&stdout_str(&plan_eff)).expect("eff plan json");
    assert_eq!(
        eff_json.get("wap_branch").and_then(JsonValue::as_str),
        Some("wap_prod")
    );
    let eff_batches: Vec<_> = eff_json
        .get("steps")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter(|s| s.get("type").and_then(JsonValue::as_str) == Some("RunIntervalBatch"))
        .collect();
    assert_eq!(eff_batches.len(), 1);
    assert_eq!(
        eff_batches[0].get("start_ts").and_then(JsonValue::as_str),
        Some("2026-10-05 00:00:00")
    );
}

#[test]
fn cli_wasm_plugin_populates_project_cache_dir() {
    let tmp = TempDir::new("karst_cli_6e_cache");
    let proj_dir = tmp.path().join("proj");
    fs::create_dir_all(proj_dir.join("models")).unwrap();
    fs::write(
        proj_dir.join("karst.toml"),
        "[project]\nname = \"wasm_cache_proj\"\ndefault_env = \"dev\"\n\n[defaults]\nmetalake = \"ml\"\ncatalog = \"lakehouse\"\n",
    )
    .unwrap();
    fs::write(
        proj_dir.join("models/m1.sql"),
        "MODEL (name lakehouse.gold.m1, kind FULL);\nSELECT 1 AS id;\n",
    )
    .unwrap();

    let wasm_path = tmp.path().join("sample.wasm");
    let init_out = run_karst(&[
        "plugin",
        "init-sample",
        "--out",
        wasm_path.to_str().unwrap(),
    ]);
    assert!(init_out.status.success(), "{}", stderr_str(&init_out));

    let wasm_bytes = fs::read(&wasm_path).unwrap();
    let expected_sha = karst_core::sha256_hex(&wasm_bytes);

    let plan_out = run_karst(&[
        "plan",
        proj_dir.to_str().unwrap(),
        "--env",
        "dev",
        "--plugin",
        wasm_path.to_str().unwrap(),
        "--json",
    ]);
    assert!(plan_out.status.success(), "{}", stderr_str(&plan_out));

    let cached = proj_dir
        .join(".karst-cache")
        .join("wasm")
        .join(format!("{expected_sha}.wasm"));
    assert!(
        cached.exists(),
        "expected cached wasm artifact at {}",
        cached.display()
    );
    assert_eq!(fs::read(&cached).unwrap(), wasm_bytes);
}

#[test]
fn cli_check_fails_without_printing_ok_on_errors() {
    let tmp = TempDir::new("karst_cli_check_fail");
    let bad_sql = tmp.path().join("bad_iceberg.sql");
    fs::write(
        &bad_sql,
        "CREATE TABLE lh.silver.events (\n  id BIGINT NOT NULL,\n  occurred_at DATETIME NOT NULL\n)\nPARTITION BY (day(occurred_at))\nPROPERTIES (\n  'format-version' = '2'\n);\n",
    )
    .unwrap();

    let out = run_karst(&["check", bad_sql.to_str().unwrap()]);
    assert!(
        !out.status.success(),
        "expected non-zero exit for invalid Iceberg timestamp precision"
    );
    let stdout = stdout_str(&out);
    let stderr = stderr_str(&out);
    assert!(
        !stdout.contains("ok:"),
        "failing `karst check` must not print `ok:` on stdout, got:\n{stdout}"
    );
    assert!(
        stderr.contains("failed:") && stderr.contains("Iceberg v2 requires microsecond"),
        "expected error details on stderr, got:\n{stderr}"
    );
}

#[test]
fn cli_phase7_compile_bundle_migrations_root_contract_check_and_doris_policy() {
    let tmp = TempDir::new("karst_cli_phase7");
    let mig_root = tmp.path().join("migrations");
    let chain_dir = mig_root.join("svc-a/migrations");
    let proj_dir = tmp.path().join("views");
    let bundle_dir = tmp.path().join("bundle_out");
    fs::create_dir_all(&chain_dir).unwrap();
    fs::create_dir_all(proj_dir.join("models")).unwrap();

    fs::write(
        chain_dir.join("20261001000000_init.sql"),
        r#"
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.records (
  id VARCHAR(64) NOT NULL,
  status VARCHAR(32) NOT NULL
)
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS ${TENANT_BUCKETS};
"#,
    )
    .unwrap();
    fs::write(
        chain_dir.join("20261205000000_add_note.sql"),
        "ALTER TABLE internal.tenant_${TENANT_SLUG}.records ADD COLUMN note VARCHAR(128);\n",
    )
    .unwrap();

    fs::write(
        proj_dir.join("karst.toml"),
        r#"[project]
name = "app_bundle"
default_env = "dev"

[defaults]
catalog = "internal"
schema = "tenant_${TENANT_SLUG}"

[vars]
TENANT_SLUG = "demo"
TENANT_BUCKETS = "8"

[lint]
tenant_schema_pattern = "tenant_${TENANT_SLUG}"
allowed_global_schemas = "internal.terminology"
"#,
    )
    .unwrap();
    fs::write(
        proj_dir.join("models/vw_records.sql"),
        r#"-- @karst.owner: svc-a
MODEL (
  name internal.tenant_${TENANT_SLUG}.vw_records,
  kind VIEW
);

SELECT
  r.id,
  COUNT(*) FILTER (WHERE r.status = 'ACTIVE') AS active_cnt,
  MAX(r.note) AS latest_note
FROM internal.tenant_${TENANT_SLUG}.records AS r
GROUP BY r.id;
"#,
    )
    .unwrap();

    let comp = run_karst(&[
        "compile",
        proj_dir.to_str().unwrap(),
        "--bundle",
        "--preserve-vars",
        "TENANT_SLUG,TENANT_BUCKETS",
        "--migrations-root",
        mig_root.to_str().unwrap(),
        "--out",
        bundle_dir.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        comp.status.success(),
        "compile --bundle failed: stdout={} stderr={}",
        stdout_str(&comp),
        stderr_str(&comp)
    );
    let manifest_raw = fs::read_to_string(bundle_dir.join("manifest.json")).unwrap();
    let manifest = parse_json(&manifest_raw).unwrap();
    assert_eq!(
        manifest.get("api_version").and_then(JsonValue::as_str),
        Some("karst.dev/bundle/v1")
    );
    assert_eq!(
        manifest
            .get("requires_chains")
            .and_then(|r| r.get("svc-a"))
            .and_then(JsonValue::as_str),
        Some("20261205000000")
    );
    let sql_out = fs::read_to_string(bundle_dir.join("001_vw_records.sql")).unwrap();
    assert!(sql_out.contains("tenant_${TENANT_SLUG}"));
    assert!(
        sql_out.contains("CASE") && !sql_out.contains("FILTER"),
        "expected FILTER (WHERE ...) rewrite in compiled bundle SQL:\n{sql_out}"
    );

    // Contract snapshot + pass check
    let lock_path = tmp.path().join("output_schema.lock.json");
    let snap_out = run_karst(&[
        "contract",
        "snapshot",
        proj_dir.to_str().unwrap(),
        "--preserve-vars",
        "TENANT_SLUG,TENANT_BUCKETS",
        "--migrations-root",
        mig_root.to_str().unwrap(),
        "--out",
        lock_path.to_str().unwrap(),
    ]);
    assert!(snap_out.status.success(), "{}", stderr_str(&snap_out));

    let chk_ok = run_karst(&[
        "contract",
        "check",
        proj_dir.to_str().unwrap(),
        "--baseline",
        lock_path.to_str().unwrap(),
        "--preserve-vars",
        "TENANT_SLUG,TENANT_BUCKETS",
        "--migrations-root",
        mig_root.to_str().unwrap(),
        "--json",
    ]);
    assert!(chk_ok.status.success(), "{}", stdout_str(&chk_ok));

    // Drop a column -> contract check must fail with exit 1
    fs::write(
        proj_dir.join("models/vw_records.sql"),
        r#"-- @karst.owner: svc-a
MODEL (
  name internal.tenant_${TENANT_SLUG}.vw_records,
  kind VIEW
);

SELECT r.id FROM internal.tenant_${TENANT_SLUG}.records AS r;
"#,
    )
    .unwrap();
    let chk_fail = run_karst(&[
        "contract",
        "check",
        proj_dir.to_str().unwrap(),
        "--baseline",
        lock_path.to_str().unwrap(),
        "--preserve-vars",
        "TENANT_SLUG,TENANT_BUCKETS",
        "--migrations-root",
        mig_root.to_str().unwrap(),
        "--json",
    ]);
    assert!(!chk_fail.status.success());
    let fail_json = parse_json(&stdout_str(&chk_fail)).unwrap();
    assert_eq!(
        fail_json.get("passed").and_then(JsonValue::as_bool),
        Some(false)
    );

    // Policy lint passes on clean project
    let lint_ok = run_karst(&[
        "lint",
        proj_dir.to_str().unwrap(),
        "--doris-policy",
        "--json",
    ]);
    assert!(
        lint_ok.status.success(),
        "expected clean project to pass --doris-policy: {}",
        stdout_str(&lint_ok)
    );

    // Policy lint flags all 4 rules on bad file
    let bad_mv = tmp.path().join("bad_mv.sql");
    fs::write(
        &bad_mv,
        r#"
CREATE MATERIALIZED VIEW internal.tenant_${TENANT_SLUG}.mv_bad
BUILD IMMEDIATE
REFRESH AUTO ON SCHEDULE EVERY 1 MINUTE
DISTRIBUTED BY HASH(id) BUCKETS 4
AS
SELECT * FROM internal.tenant_${TENANT_SLUG}.records r
JOIN other_schema.leaked l ON r.id = l.id
WHERE r.id = UUID();
"#,
    )
    .unwrap();
    let lint_bad = run_karst(&["lint", bad_mv.to_str().unwrap(), "--doris-policy", "--json"]);
    assert!(!lint_bad.status.success());
    let lint_bad_json = parse_json(&stdout_str(&lint_bad)).unwrap();
    let rules: std::collections::BTreeSet<String> = lint_bad_json
        .get("diagnostics")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(|d| {
            d.get("rule")
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        })
        .collect();
    assert!(rules.contains("K_NO_SCHEDULED_MTMV"), "{rules:?}");
    assert!(rules.contains("K_NO_SELECT_STAR"), "{rules:?}");
    assert!(rules.contains("K_TENANT_ISOLATION"), "{rules:?}");
    assert!(rules.contains("K_NO_NONDETERMINISTIC_MTMV"), "{rules:?}");
}

#[test]
fn cli_ci_check_plugin_lints_external_sources_and_fails_on_error() {
    let tmp = TempDir::new("karst_cli_ci_check_plugin");
    let proj_dir = tmp.path().join("views");
    let models_dir = proj_dir.join("models");
    fs::create_dir_all(&models_dir).unwrap();

    fs::write(
        proj_dir.join("karst.toml"),
        r#"[project]
name = "plugin-policy-test"
default_env = "prod"

[defaults]
catalog = "internal"
schema = "tenant_demo"

[paths]
models = "models"
"#,
    )
    .unwrap();
    fs::write(
        models_dir.join("vw_raw.sql"),
        r#"MODEL (name internal.tenant_demo.vw_raw, kind VIEW);
SELECT p.patient_id
FROM internal.tenant_demo.patients p
JOIN internal.tenant_demo.part2_consents c ON c.patient_id = p.patient_id;
"#,
    )
    .unwrap();

    let err_wasm = tmp.path().join("flag_external.wasm");
    let err_bytes = karst_wasm::build_substr_lint_plugin(
        "\"external_sources\": [\"internal.tenant_demo.part2_consents\"",
        r#"{"diagnostics":[{"severity":"error","model":"vw_raw","message":"policy error triggered by external_sources"}]}"#,
        r#"{"diagnostics":[]}"#,
    );
    fs::write(&err_wasm, err_bytes).unwrap();

    let fail_out = run_karst(&[
        "ci-check",
        proj_dir.to_str().unwrap(),
        "--plugin",
        err_wasm.to_str().unwrap(),
    ]);
    assert!(
        !fail_out.status.success(),
        "expected ci-check --plugin error diagnostic to exit non-zero, stdout:\n{}\nstderr:\n{}",
        stdout_str(&fail_out),
        stderr_str(&fail_out)
    );
    let combined = format!("{}\n{}", stdout_str(&fail_out), stderr_str(&fail_out));
    assert!(
        combined.contains("[plugin:ERROR]") && combined.contains("external_sources"),
        "expected plugin error message in output:\n{combined}"
    );

    let pass_wasm = tmp.path().join("clean.wasm");
    let pass_bytes = karst_wasm::build_substr_lint_plugin(
        "nonexistent_table_xyz",
        r#"{"diagnostics":[{"severity":"error","model":"vw_raw","message":"should not fire"}]}"#,
        r#"{"diagnostics":[]}"#,
    );
    fs::write(&pass_wasm, pass_bytes).unwrap();
    let pass_out = run_karst(&[
        "ci-check",
        proj_dir.to_str().unwrap(),
        "--plugin",
        pass_wasm.to_str().unwrap(),
    ]);
    assert!(
        pass_out.status.success(),
        "expected clean plugin to pass ci-check, stdout:\n{}\nstderr:\n{}",
        stdout_str(&pass_out),
        stderr_str(&pass_out)
    );
}

#[test]
fn cli_catalog_push_dry_run_and_catalog_export_graph_and_openlineage() {
    let tmp = TempDir::new("karst_cli_catalog_push_export");
    let proj_dir = tmp.path().join("proj");
    let models_dir = proj_dir.join("models");
    fs::create_dir_all(&models_dir).unwrap();

    fs::write(
        proj_dir.join("karst.toml"),
        r#"[project]
name = "catalog-cli-test"
default_env = "prod"

[defaults]
metalake = "azra"
catalog = "internal"
schema = "tenant_template"

[paths]
models = "models"
"#,
    )
    .unwrap();

    fs::write(
        proj_dir.join("catalog.toml"),
        r#"[[table]]
name = "azra.internal.tenant_template.facilities"
storage = "doris"
comment = "Facility directory"
domain = "directory"
columns = "id:VARCHAR(64):not_null, name:VARCHAR(128):not_null"

[[table]]
name = "azra.internal.tenant_template.referrals"
storage = "doris"
comment = "Referral records"
domain = "navigation"
tags = "tier:silver"
relations = "facility_id->facilities.id(N:1)[entity=facility]"
columns = "referral_id:VARCHAR(64):not_null, facility_id:VARCHAR(64):not_null, patient_mrn:VARCHAR(64):not_null"
"col_comment.patient_mrn" = "Patient MRN"
"col_tags.patient_mrn" = "classification:phi"
"col_tags.facility_id" = "rls:servicing_facility"
"#,
    )
    .unwrap();

    fs::write(
        models_dir.join("vw_facility_referrals.sql"),
        r#"-- @karst.domain: navigation
-- @karst.tags: tier:gold
MODEL (
  name internal.tenant_template.vw_facility_referrals,
  kind VIEW,
  description 'Aggregated referrals per facility'
);
SELECT
  r.facility_id,
  COUNT(DISTINCT r.patient_mrn) AS patient_count
FROM internal.tenant_template.referrals AS r
INNER JOIN internal.tenant_template.facilities AS f
  ON r.facility_id = f.id
GROUP BY r.facility_id;
"#,
    )
    .unwrap();

    let proj_str = proj_dir.to_str().unwrap();

    // 1. `karst catalog-push <proj_dir> --include-sources --dry-run`
    let push_out = run_karst(&["catalog-push", proj_str, "--include-sources", "--dry-run"]);
    assert!(
        push_out.status.success(),
        "catalog-push failed:\n{}",
        stderr_str(&push_out)
    );
    let push_json = parse_json(&stdout_str(&push_out)).expect("catalog-push json");
    assert_eq!(
        push_json.get("metalake").and_then(JsonValue::as_str),
        Some("azra")
    );
    assert_eq!(
        push_json.get("dry_run").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        push_json.get("table_count").and_then(JsonValue::as_i64),
        Some(3)
    );
    let req_tags: Vec<&str> = push_json
        .get("required_tags")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(JsonValue::as_str)
        .collect();
    assert!(req_tags.contains(&"classification:phi"));
    assert!(req_tags.contains(&"rls:servicing_facility"));
    assert!(req_tags.contains(&"tier:gold"));

    // 2. `karst catalog-export <proj_dir> --format catalog-graph`
    let graph_out = run_karst(&["catalog-export", proj_str, "--format", "catalog-graph"]);
    assert!(
        graph_out.status.success(),
        "catalog-export catalog-graph failed:\n{}",
        stderr_str(&graph_out)
    );
    let graph_json = parse_json(&stdout_str(&graph_out)).expect("catalog-graph json");
    assert_eq!(
        graph_json.get("api_version").and_then(JsonValue::as_str),
        Some("karst.dev/catalog-graph/v1")
    );
    assert_eq!(
        graph_json
            .get("inferred_joins")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::len),
        Some(1)
    );
    assert_eq!(
        graph_json
            .get("declared_relations")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::len),
        Some(2)
    );

    // 3. `karst catalog-export <proj_dir> --format openlineage --namespace azra://dvv`
    let ol_out = run_karst(&[
        "catalog-export",
        proj_str,
        "--format",
        "openlineage",
        "--namespace",
        "azra://dvv",
    ]);
    assert!(
        ol_out.status.success(),
        "catalog-export openlineage failed:\n{}",
        stderr_str(&ol_out)
    );
    let ol_json = parse_json(&stdout_str(&ol_out)).expect("openlineage json");
    let events = ol_json.as_array().expect("events array");
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].get("eventType").and_then(JsonValue::as_str),
        Some("COMPLETE")
    );
    assert_eq!(
        events[0]
            .get("job")
            .and_then(|j| j.get("namespace"))
            .and_then(JsonValue::as_str),
        Some("azra://dvv")
    );
}

#[test]
fn cli_upstream_manifest_and_lint_ignore_flags() {
    let tmp = TempDir::new("karst_cli_v049_features");

    // --- 1. `--upstream-manifest` on compile & contract snapshot ---
    let up_dir = tmp.path().join("up");
    let down_dir = tmp.path().join("down");
    let up_out = tmp.path().join("up_dist");
    let down_out = tmp.path().join("down_dist");
    let ddl_file = tmp.path().join("base.sql");
    fs::create_dir_all(up_dir.join("models")).unwrap();
    fs::create_dir_all(down_dir.join("models")).unwrap();
    let mig_root = tmp.path().join("migs");
    fs::create_dir_all(mig_root.join("core/migrations")).unwrap();

    fs::write(
        mig_root.join("core/migrations/20261210000001_events.sql"),
        "CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.events (\n\
           patient_id VARCHAR(64) NOT NULL,\n\
           created_at DATETIME(6) NOT NULL,\n\
           init_date DATE NULL\n\
         ) DUPLICATE KEY(patient_id)\n\
         DISTRIBUTED BY HASH(patient_id) BUCKETS ${TENANT_BUCKETS};\n",
    )
    .unwrap();
    fs::write(&ddl_file, "-- placeholder\n").unwrap();

    let proj_toml = "[project]\nname = \"b\"\ndefault_env = \"prod\"\n\n\
                     [defaults]\ncatalog = \"internal\"\nschema = \"tenant_${TENANT_SLUG}\"\n\n\
                     [paths]\nmodels = \"models\"\n\n\
                     [bundle]\ntier = \"analytics\"\nplane = \"product\"\n\
                     preserve_vars = [\"TENANT_SLUG\", \"TENANT_BUCKETS\"]\n";
    fs::write(up_dir.join("karst.toml"), proj_toml).unwrap();
    fs::write(
        up_dir.join("models/mv_a.sql"),
        "MODEL (\n\
           name internal.tenant_${TENANT_SLUG}.mv_a,\n\
           kind MATERIALIZED_VIEW (refresh MANUAL)\n\
         );\n\
         SELECT patient_id, DATEDIFF(DATE(created_at), init_date) AS days_diff\n\
         FROM internal.tenant_${TENANT_SLUG}.events;\n",
    )
    .unwrap();

    let up_compile = run_karst(&[
        "compile",
        up_dir.to_str().unwrap(),
        "--bundle",
        "--preserve-vars",
        "TENANT_SLUG,TENANT_BUCKETS",
        "--migrations-root",
        mig_root.to_str().unwrap(),
        "--out",
        up_out.to_str().unwrap(),
    ]);
    assert!(
        up_compile.status.success(),
        "upstream compile failed: {}",
        stderr_str(&up_compile)
    );

    fs::write(down_dir.join("karst.toml"), proj_toml).unwrap();
    fs::write(
        down_dir.join("models/vw_b.sql"),
        "MODEL (\n\
           name internal.tenant_${TENANT_SLUG}.vw_b,\n\
           kind VIEW\n\
         );\n\
         SELECT patient_id, days_diff FROM internal.tenant_${TENANT_SLUG}.mv_a;\n",
    )
    .unwrap();
    let up_manifest = up_out.join("manifest.json");
    let down_compile = run_karst(&[
        "compile",
        down_dir.to_str().unwrap(),
        "--bundle",
        "--preserve-vars",
        "TENANT_SLUG,TENANT_BUCKETS",
        "--upstream-manifest",
        up_manifest.to_str().unwrap(),
        "--out",
        down_out.to_str().unwrap(),
    ]);
    assert!(
        down_compile.status.success(),
        "downstream compile failed: {}",
        stderr_str(&down_compile)
    );
    let down_manifest =
        parse_json(&fs::read_to_string(down_out.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(
        down_manifest
            .get("requires_chains")
            .and_then(|c| c.get("core"))
            .and_then(JsonValue::as_str),
        Some("20261210000001")
    );
    let snap_out = run_karst(&[
        "contract",
        "snapshot",
        down_dir.to_str().unwrap(),
        "--preserve-vars",
        "TENANT_SLUG,TENANT_BUCKETS",
        "--upstream-manifest",
        up_manifest.to_str().unwrap(),
    ]);
    assert!(
        snap_out.status.success(),
        "contract snapshot failed: {}",
        stderr_str(&snap_out)
    );
    assert!(
        stdout_str(&snap_out).contains("\"INT\""),
        "expected inferred INT in contract snapshot:\n{}",
        stdout_str(&snap_out)
    );

    // --- 2. `--ignore-rule` and `--ignore-files` on `karst lint` ---
    let lint_dir = tmp.path().join("lint_mig");
    fs::create_dir_all(&lint_dir).unwrap();
    fs::write(
        lint_dir.join("20261204000001_old.sql"),
        "CREATE MATERIALIZED VIEW internal.tenant_${TENANT_SLUG}.mv_old\n\
         REFRESH AUTO ON SCHEDULE EVERY 5 MINUTE\n\
         AS SELECT id FROM internal.tenant_${TENANT_SLUG}.events;\n",
    )
    .unwrap();
    fs::write(
        lint_dir.join("20261210000001_new.sql"),
        "CREATE MATERIALIZED VIEW internal.tenant_${TENANT_SLUG}.mv_new\n\
         REFRESH AUTO ON MANUAL\n\
         AS SELECT id FROM internal.tenant_${TENANT_SLUG}.events;\n",
    )
    .unwrap();

    // Without ignores: fails with K_NO_SCHEDULED_MTMV
    let lint_fail = run_karst(&[
        "lint",
        lint_dir.to_str().unwrap(),
        "--doris-policy",
        "--var",
        "TENANT_SLUG=demo",
    ]);
    assert!(!lint_fail.status.success());
    assert!(stdout_str(&lint_fail).contains("K_NO_SCHEDULED_MTMV"));

    // With scoped --ignore-rule: passes
    let lint_rule_ok = run_karst(&[
        "lint",
        lint_dir.to_str().unwrap(),
        "--doris-policy",
        "--var",
        "TENANT_SLUG=demo",
        "--ignore-rule",
        "K_NO_SCHEDULED_MTMV:*20261204*.sql",
    ]);
    assert!(
        lint_rule_ok.status.success(),
        "expected lint with --ignore-rule to pass: {}",
        stdout_str(&lint_rule_ok)
    );

    // Still catches a different violation (SELECT *) in the ignored-rule file
    fs::write(
        lint_dir.join("20261204000001_old.sql"),
        "CREATE MATERIALIZED VIEW internal.tenant_${TENANT_SLUG}.mv_old\n\
         REFRESH AUTO ON SCHEDULE EVERY 5 MINUTE\n\
         AS SELECT * FROM internal.tenant_${TENANT_SLUG}.events;\n",
    )
    .unwrap();
    let lint_still_catches = run_karst(&[
        "lint",
        lint_dir.to_str().unwrap(),
        "--doris-policy",
        "--var",
        "TENANT_SLUG=demo",
        "--ignore-rule",
        "K_NO_SCHEDULED_MTMV:*20261204*.sql",
    ]);
    assert!(!lint_still_catches.status.success());
    assert!(stdout_str(&lint_still_catches).contains("K_NO_SELECT_STAR"));
    assert!(!stdout_str(&lint_still_catches).contains("K_NO_SCHEDULED_MTMV"));

    // With --ignore-files: skips the entire file and passes
    let lint_file_ok = run_karst(&[
        "lint",
        lint_dir.to_str().unwrap(),
        "--doris-policy",
        "--var",
        "TENANT_SLUG=demo",
        "--ignore-files",
        "*20261204*.sql",
    ]);
    assert!(
        lint_file_ok.status.success(),
        "expected lint with --ignore-files to pass: {}",
        stdout_str(&lint_file_ok)
    );
}

#[test]
fn test_catalog_push_overrides_preserve_vars_merges_proto_and_loads_upstream_manifest() {
    let tmp = TempDir::new("catalog-push-hardening");
    let dir = tmp.path.clone();
    let app_dir = dir.join("app");
    let app_models = app_dir.join("models");
    let app_dist = app_dir.join("dist");
    let analytics_dir = dir.join("analytics");
    let analytics_models = analytics_dir.join("models");
    let proto_dir = dir.join("proto");
    let ddl_dir = dir.join("ddl");
    fs::create_dir_all(&app_models).unwrap();
    fs::create_dir_all(&app_dist).unwrap();
    fs::create_dir_all(&analytics_models).unwrap();
    fs::create_dir_all(&proto_dir).unwrap();
    fs::create_dir_all(&ddl_dir).unwrap();

    fs::write(
        ddl_dir.join("patients.sql"),
        "CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.patients (\n\
           patient_id BIGINT NOT NULL,\n\
           mrn VARCHAR(64)\n\
         ) ENGINE=OLAP;\n",
    )
    .unwrap();
    fs::write(
        proto_dir.join("patients.proto"),
        "syntax = \"proto3\";\n\
         package azra.clinical.v1;\n\
         message PatientRecord {\n\
           option (azra.common.v1.table_meta) = {\n\
             table_name: \"patients\"\n\
             database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT\n\
             sync_tier: LAKEHOUSE_SYNC_TIER_WHOLE_TABLE\n\
             writer_service: \"hl7-ingest-worker\"\n\
           };\n\
           int64 patient_id = 1 [(azra.common.v1.column_meta) = {\n\
             doris_type: \"BIGINT\"\n\
             nullable: false\n\
           }];\n\
           string mrn = 2 [(azra.common.v1.column_meta) = {\n\
             doris_type: \"VARCHAR(64)\"\n\
             nullable: true\n\
           }];\n\
         }\n",
    )
    .unwrap();

    // Verify proto + DDL merge preserves proto metadata & tags instead of overwriting with bare DDL.
    let merged_out = run_karst(&[
        "catalog-push",
        "--proto-dir",
        proto_dir.to_str().unwrap(),
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=template",
        "--metalake",
        "azra",
        "--include-schema",
        "--dry-run",
        "--json",
    ]);
    assert!(
        merged_out.status.success(),
        "merged catalog-push failed: stderr={} stdout={}",
        String::from_utf8_lossy(&merged_out.stderr),
        stdout_str(&merged_out)
    );
    let merged_json = stdout_str(&merged_out);
    assert!(
        !merged_json.contains("${TENANT_SLUG}"),
        "expected TENANT_SLUG rendered: {merged_json}"
    );
    assert!(
        merged_json.contains("\"schema\": \"tenant_template\""),
        "{merged_json}"
    );
    assert!(
        merged_json.contains("source:proto"),
        "proto tag wiped by DDL: {merged_json}"
    );
    assert!(
        merged_json.contains("\"columns\""),
        "expected --include-schema columns: {merged_json}"
    );

    // Verify --var TENANT_SLUG=template overrides bundle.preserve_vars and upstream_manifests propagate tags.
    fs::write(
        app_dir.join("karst.toml"),
        "[project]\nname = \"app\"\ndefault_env = \"prod\"\n\
         [defaults]\ncatalog = \"internal\"\nschema = \"tenant_${TENANT_SLUG}\"\n\
         [bundle]\npreserve_vars = [\"TENANT_SLUG\"]\n",
    )
    .unwrap();
    fs::write(
        app_models.join("mv_patients.sql"),
        "-- @karst.owner: platform\n\
         -- @karst.tier: app\n\
         -- @karst.domain: clinical-core\n\
         -- @karst.tags: classification:phi\n\
         -- @karst.col_tags.mrn: classification:phi\n\
         MODEL (\n  name internal.tenant_${TENANT_SLUG}.mv_patients,\n  kind VIEW\n);\n\
         SELECT patient_id, mrn FROM internal.tenant_${TENANT_SLUG}.patients;\n",
    )
    .unwrap();
    let app_compile = run_karst(&[
        "compile",
        app_dir.to_str().unwrap(),
        "--bundle",
        "--preserve-vars",
        "TENANT_SLUG",
        "--ddl-dir",
        ddl_dir.to_str().unwrap(),
        "--out",
        app_dist.to_str().unwrap(),
    ]);
    assert!(
        app_compile.status.success(),
        "app compile failed: {}",
        String::from_utf8_lossy(&app_compile.stderr)
    );

    fs::write(
        analytics_dir.join("karst.toml"),
        "[project]\nname = \"analytics\"\ndefault_env = \"prod\"\n\
         [defaults]\ncatalog = \"internal\"\nschema = \"tenant_${TENANT_SLUG}\"\n\
         [bundle]\npreserve_vars = [\"TENANT_SLUG\"]\n\
         upstream_manifests = [\"../app/dist/manifest.json\"]\n",
    )
    .unwrap();
    fs::write(
        analytics_models.join("vw_summary.sql"),
        "-- @karst.owner: analytics\n\
         -- @karst.tier: analytics\n\
         MODEL (\n  name internal.tenant_${TENANT_SLUG}.vw_summary,\n  kind VIEW\n);\n\
         SELECT patient_id, mrn FROM internal.tenant_${TENANT_SLUG}.mv_patients;\n",
    )
    .unwrap();
    let view_out = run_karst(&[
        "catalog-push",
        analytics_dir.to_str().unwrap(),
        "--var",
        "TENANT_SLUG=template",
        "--metalake",
        "azra",
        "--include-schema",
        "--dry-run",
        "--json",
    ]);
    assert!(
        view_out.status.success(),
        "view catalog-push failed: stderr={} stdout={}",
        String::from_utf8_lossy(&view_out.stderr),
        stdout_str(&view_out)
    );
    let view_json = stdout_str(&view_out);
    assert!(
        !view_json.contains("${TENANT_SLUG}"),
        "preserve_vars blocked --var TENANT_SLUG=template: {view_json}"
    );
    assert!(
        view_json.contains("\"schema\": \"tenant_template\""),
        "{view_json}"
    );
    assert!(view_json.contains("\"kind\": \"VIEW\""), "{view_json}");
    assert!(
        view_json.contains("\"owner\": \"analytics\""),
        "{view_json}"
    );
    assert!(view_json.contains("\"tier\": \"analytics\""), "{view_json}");
    assert!(
        view_json.contains("\"classification:phi\""),
        "expected inherited classification:phi from upstream manifest: {view_json}"
    );
}
