use std::time::{SystemTime, UNIX_EPOCH};

use karst_state::{
    compute_missing_batches, format_utc_timestamp, parse_utc_timestamp, EnvBindingRecord,
    IntervalSet, PlanRecord, SnapshotRecord, SqliteStateStore, StateError, StateStore,
    TimeInterval, CURRENT_SCHEMA_VERSION,
};

fn make_snapshot(id: &str, model: &str, created_at: i64) -> SnapshotRecord {
    SnapshotRecord {
        snapshot_id: id.to_string(),
        model_name: model.to_string(),
        data_hash: format!("d_{id}"),
        physical_hash: format!("p_{id}"),
        meta_hash: format!("m_{id}"),
        storage_kind: "iceberg".to_string(),
        physical_targets_json: "primary:iceberg:lakehouse.mesh__s.t".to_string(),
        schema_json: "id|BIGINT|false".to_string(),
        upstream_ids_json: String::new(),
        created_at,
    }
}

fn make_plan(id: &str, env: &str, epoch: i64, plan_json: &str, created_at: i64) -> PlanRecord {
    PlanRecord {
        plan_id: id.to_string(),
        env_name: env.to_string(),
        base_env_epoch: epoch,
        status: "planned".to_string(),
        plan_json: plan_json.to_string(),
        catalog_snapshot_json: "{}".to_string(),
        temporal_workflow_id: None,
        created_at,
        completed_at: None,
    }
}

#[test]
fn utc_timestamp_parse_and_format_round_trip() {
    for sample in [
        "1970-01-01 00:00:00",
        "2024-02-29 23:59:59",
        "2026-11-30 00:00:00",
        "2026-12-01 18:45:12",
    ] {
        let ts = parse_utc_timestamp(sample).unwrap();
        assert_eq!(format_utc_timestamp(ts), sample);
    }
    let ts = parse_utc_timestamp("1970-01-01").unwrap();
    assert_eq!(ts, 0);
}

#[test]
fn sqlite_schema_migrations_tracks_current_version() {
    let store = SqliteStateStore::open_in_memory().unwrap();
    assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
}

#[test]
fn sqlite_v1_database_migrates_to_v2_and_carries_forward_intervals() {
    use karst_state::sqlite_ffi::SqliteConn;

    let tmp = std::env::temp_dir().join(format!("karst_v1_migrate_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        let conn = SqliteConn::open(tmp.to_str().unwrap()).unwrap();
        conn.exec_batch(
            "CREATE TABLE snapshots (
                snapshot_id TEXT PRIMARY KEY,
                model_name TEXT NOT NULL,
                data_hash TEXT NOT NULL,
                physical_hash TEXT NOT NULL,
                meta_hash TEXT NOT NULL,
                storage_kind TEXT NOT NULL,
                physical_targets_json TEXT NOT NULL,
                schema_json TEXT NOT NULL,
                upstream_ids_json TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE environment_bindings (
                env_name TEXT NOT NULL,
                model_name TEXT NOT NULL,
                snapshot_id TEXT NOT NULL,
                virtual_ref TEXT NOT NULL,
                view_cutoff_ts INTEGER,
                PRIMARY KEY (env_name, model_name)
            );",
        )
        .unwrap();
    }

    let store = SqliteStateStore::open(&tmp).unwrap();
    assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

    store
        .put_snapshot(&make_snapshot("snap_v1", "silver.orders", 100))
        .unwrap();
    store
        .put_snapshot(&make_snapshot("snap_v2", "silver.orders", 200))
        .unwrap();
    store
        .record_intervals(
            "snap_v1",
            "primary",
            &[TimeInterval::new(1_000, 2_000).unwrap()],
            "plan_1",
            100,
        )
        .unwrap();

    store
        .set_snapshot_change_meta("snap_v2", "forward_only", Some("snap_v1"))
        .unwrap();
    assert_eq!(
        store.get_snapshot_change_meta("snap_v2").unwrap(),
        (
            Some("forward_only".to_string()),
            Some("snap_v1".to_string())
        )
    );

    let carried = store
        .carry_forward_intervals("snap_v1", "snap_v2", "primary", "plan_2", 200)
        .unwrap();
    assert_eq!(carried, 1);
    let ivs = store.get_intervals("snap_v2", "primary").unwrap();
    assert_eq!(ivs.ranges(), &[TimeInterval::new(1_000, 2_000).unwrap()]);

    drop(store);
    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn interval_algebra_coalescing_quantize_and_lookback() {
    let a = TimeInterval::new(0, 3600).unwrap();
    let b = TimeInterval::new(3600, 7200).unwrap();
    let c = TimeInterval::new(1800, 5400).unwrap();
    let set = IntervalSet::from_ranges(vec![b, c, a]);
    assert_eq!(set.ranges(), &[TimeInterval::new(0, 7200).unwrap()]);

    let sub = set.subtract(&IntervalSet::from_ranges(vec![TimeInterval::new(
        1800, 3600,
    )
    .unwrap()]));
    assert_eq!(
        sub.ranges(),
        &[
            TimeInterval::new(0, 1800).unwrap(),
            TimeInterval::new(3600, 7200).unwrap(),
        ]
    );

    // 23 hourly upstream intervals do NOT unlock a daily downstream batch
    let partial_day = IntervalSet::from_ranges(vec![TimeInterval::new(0, 23 * 3600).unwrap()]);
    assert!(partial_day.quantize_down(86_400).is_empty());

    let full_day = IntervalSet::from_ranges(vec![TimeInterval::new(0, 86_400).unwrap()]);
    assert_eq!(
        full_day.quantize_down(86_400).ranges(),
        &[TimeInterval::new(0, 86_400).unwrap()]
    );

    let target = TimeInterval::new(0, 3 * 86_400).unwrap();
    let filled = IntervalSet::from_ranges(vec![TimeInterval::new(0, 2 * 86_400).unwrap()]);
    let upstream = vec![IntervalSet::from_ranges(vec![target])];
    // Lookback = 1 batch re-includes day 2..3 (only missing) + lookback of 1 day => [2..3)
    // Lookback = 2 batches re-includes day 1..2 as well => [1..2), [2..3)
    let batches = compute_missing_batches(target, &filled, &upstream, 86_400, 2, false);
    assert_eq!(
        batches,
        vec![
            TimeInterval::new(86_400, 2 * 86_400).unwrap(),
            TimeInterval::new(2 * 86_400, 3 * 86_400).unwrap(),
        ]
    );
}

#[test]
fn sqlite_store_round_trip_and_idempotent_intervals() {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("karst_state_test_{suffix}.db"));
    {
        let store = SqliteStateStore::open(&db_path).unwrap();
        let snap = make_snapshot("snap_1", "ml.lakehouse.silver.orders", 100);
        store.put_snapshot(&snap).unwrap();
        // Idempotent second put
        store.put_snapshot(&snap).unwrap();
        assert_eq!(store.get_snapshot("snap_1").unwrap().unwrap(), snap);

        store
            .record_plan(&make_plan("plan_1", "prod", 0, "{}", 100))
            .unwrap();

        let h1 = TimeInterval::new(0, 3600).unwrap();
        let h2 = TimeInterval::new(3600, 7200).unwrap();
        // Record h1 twice (Temporal retry simulation) + adjacent h2 => coalesces to [0, 7200)
        store
            .record_intervals("snap_1", "primary", &[h1], "plan_1", 101)
            .unwrap();
        store
            .record_intervals("snap_1", "primary", &[h1], "plan_1", 102)
            .unwrap();
        let merged = store
            .record_intervals("snap_1", "primary", &[h2], "plan_1", 103)
            .unwrap();
        assert_eq!(merged.ranges(), &[TimeInterval::new(0, 7200).unwrap()]);

        let next_epoch = store
            .promote_environment(
                "prod",
                0,
                "plan_1",
                &[EnvBindingRecord {
                    env_name: "prod".to_string(),
                    model_name: "ml.lakehouse.silver.orders".to_string(),
                    snapshot_id: "snap_1".to_string(),
                    virtual_ref: "prod_silver.orders".to_string(),
                    view_cutoff_ts: None,
                }],
                None,
                105,
            )
            .unwrap();
        assert_eq!(next_epoch, 1);
        assert_eq!(store.get_plan("plan_1").unwrap().unwrap().status, "applied");
    }

    // Reopen persisted file DB to verify durability
    {
        let store = SqliteStateStore::open(&db_path).unwrap();
        assert_eq!(store.get_environment("prod").unwrap().unwrap().env_epoch, 1);
        assert_eq!(
            store.get_intervals("snap_1", "primary").unwrap().ranges(),
            &[TimeInterval::new(0, 7200).unwrap()]
        );
    }
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
    let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
}

#[test]
fn optimistic_env_epoch_fencing_blocks_stale_promotion() {
    let store = SqliteStateStore::open_in_memory().unwrap();
    store.put_snapshot(&make_snapshot("s1", "m", 100)).unwrap();
    store.put_snapshot(&make_snapshot("s2", "m", 101)).unwrap();
    store
        .record_plan(&make_plan("p1", "prod", 0, "{}", 100))
        .unwrap();
    store
        .record_plan(&make_plan("p2", "prod", 0, "{}", 101))
        .unwrap();

    let b1 = vec![EnvBindingRecord {
        env_name: "prod".to_string(),
        model_name: "m".to_string(),
        snapshot_id: "s1".to_string(),
        virtual_ref: "prod.m".to_string(),
        view_cutoff_ts: None,
    }];
    assert_eq!(
        store
            .promote_environment("prod", 0, "p1", &b1, None, 100)
            .unwrap(),
        1
    );

    let b2 = vec![EnvBindingRecord {
        snapshot_id: "s2".to_string(),
        ..b1[0].clone()
    }];
    let err = store
        .promote_environment("prod", 0, "p2", &b2, None, 102)
        .unwrap_err();
    assert_eq!(
        err,
        StateError::EpochMismatch {
            env: "prod".to_string(),
            expected: 0,
            actual: 1,
        }
    );
    assert_eq!(
        store.get_environment_bindings("prod").unwrap()[0].snapshot_id,
        "s1"
    );
}

#[test]
fn enforces_hybrid_tiered_watermark_and_eviction_invariants() {
    let store = SqliteStateStore::open_in_memory().unwrap();
    let snap = make_snapshot("hyb_1", "analytics.events", 100);
    store.put_snapshot(&snap).unwrap();
    store
        .record_plan(&make_plan("p1", "prod", 0, "{}", 100))
        .unwrap();
    store
        .record_plan(&make_plan("p2", "prod", 1, "{}", 200))
        .unwrap();

    // Initial cutoff at t=1000
    let binding_1000 = vec![EnvBindingRecord {
        env_name: "prod".to_string(),
        model_name: "analytics.events".to_string(),
        snapshot_id: "hyb_1".to_string(),
        virtual_ref: "prod.events".to_string(),
        view_cutoff_ts: Some(1000),
    }];
    store
        .promote_environment("prod", 0, "p1", &binding_1000, None, 100)
        .unwrap();

    // Attempting to advance cutoff to 2000 without cold coverage [1000, 2000) fails
    let binding_2000 = vec![EnvBindingRecord {
        view_cutoff_ts: Some(2000),
        ..binding_1000[0].clone()
    }];
    let err = store
        .promote_environment("prod", 1, "p2", &binding_2000, None, 200)
        .unwrap_err();
    assert!(matches!(err, StateError::WatermarkViolation(_)));

    // Record cold Iceberg offload [0, 2000), then advancing cutoff succeeds
    store
        .record_intervals(
            "hyb_1",
            "cold",
            &[TimeInterval::new(0, 2000).unwrap()],
            "p2",
            200,
        )
        .unwrap();
    assert_eq!(
        store
            .promote_environment("prod", 1, "p2", &binding_2000, None, 201)
            .unwrap(),
        2
    );

    // Eviction guard: <= view_cutoff_ts (2000) allowed; > 2000 rejected
    assert!(store
        .can_evict_hot_partitions("prod", "analytics.events", 2000)
        .is_ok());
    let evict_err = store
        .can_evict_hot_partitions("prod", "analytics.events", 2500)
        .unwrap_err();
    assert!(matches!(evict_err, StateError::WatermarkViolation(_)));
}

#[test]
fn gc_candidates_respect_active_envs_ttl_and_recent_plans() {
    let store = SqliteStateStore::open_in_memory().unwrap();
    for id in ["snap_prod", "snap_pinned_plan", "snap_expired_pr"] {
        store.put_snapshot(&make_snapshot(id, "m", 10)).unwrap();
    }

    // Active prod env pins snap_prod
    store
        .record_plan(&make_plan("plan_prod", "prod", 0, "snap_prod", 10))
        .unwrap();
    store
        .promote_environment(
            "prod",
            0,
            "plan_prod",
            &[EnvBindingRecord {
                env_name: "prod".to_string(),
                model_name: "m".to_string(),
                snapshot_id: "snap_prod".to_string(),
                virtual_ref: "prod.m".to_string(),
                view_cutoff_ts: None,
            }],
            None,
            10,
        )
        .unwrap();

    // Recent applied plan pins snap_pinned_plan
    store
        .record_plan(&make_plan("plan_recent", "dev", 0, "snap_pinned_plan", 20))
        .unwrap();
    store
        .promote_environment("dev", 0, "plan_recent", &[], None, 20)
        .unwrap();

    // Expired PR env (expires_at = 50, now_ts = 100) with older plan not in top 2
    store
        .record_plan(&make_plan("plan_pr", "pr_99", 0, "snap_expired_pr", 5))
        .unwrap();
    store
        .promote_environment(
            "pr_99",
            0,
            "plan_pr",
            &[EnvBindingRecord {
                env_name: "pr_99".to_string(),
                model_name: "m".to_string(),
                snapshot_id: "snap_expired_pr".to_string(),
                virtual_ref: "pr_99.m".to_string(),
                view_cutoff_ts: None,
            }],
            Some(50),
            5,
        )
        .unwrap();

    let candidates = store.find_gc_candidates(2, 100).unwrap();
    let ids: Vec<&str> = candidates.iter().map(|s| s.snapshot_id.as_str()).collect();
    assert_eq!(ids, vec!["snap_expired_pr"]);
}

#[test]
fn list_environments_plan_history_and_expire_environment_for_gc() {
    let store = SqliteStateStore::open_in_memory().unwrap();
    for id in ["s_a1", "s_a2", "s_b1"] {
        store.put_snapshot(&make_snapshot(id, "m", 10)).unwrap();
    }

    // Populate "pr_beta" and "alpha" to verify deterministic alphabetical ordering
    store
        .record_plan(&make_plan("p_b1", "pr_beta", 0, "s_b1", 100))
        .unwrap();
    store
        .promote_environment(
            "pr_beta",
            0,
            "p_b1",
            &[EnvBindingRecord {
                env_name: "pr_beta".to_string(),
                model_name: "m".to_string(),
                snapshot_id: "s_b1".to_string(),
                virtual_ref: "pr_beta.m".to_string(),
                view_cutoff_ts: None,
            }],
            None,
            100,
        )
        .unwrap();

    // Two plans on "alpha" sharing the same timestamp to verify base_env_epoch DESC tie-breaker
    store
        .record_plan(&make_plan("p_a1", "alpha", 0, "s_a1", 200))
        .unwrap();
    store
        .promote_environment(
            "alpha",
            0,
            "p_a1",
            &[EnvBindingRecord {
                env_name: "alpha".to_string(),
                model_name: "m".to_string(),
                snapshot_id: "s_a1".to_string(),
                virtual_ref: "alpha.m".to_string(),
                view_cutoff_ts: None,
            }],
            None,
            200,
        )
        .unwrap();
    store
        .record_plan(&make_plan("p_a2", "alpha", 1, "s_a2", 200))
        .unwrap();
    store
        .promote_environment(
            "alpha",
            1,
            "p_a2",
            &[EnvBindingRecord {
                env_name: "alpha".to_string(),
                model_name: "m".to_string(),
                snapshot_id: "s_a2".to_string(),
                virtual_ref: "alpha.m".to_string(),
                view_cutoff_ts: None,
            }],
            None,
            200,
        )
        .unwrap();

    let envs = store.list_environments().unwrap();
    let names: Vec<&str> = envs.iter().map(|e| e.env_name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "pr_beta"]);

    let all_alpha = store.list_plans("alpha", 10).unwrap();
    let alpha_ids: Vec<&str> = all_alpha.iter().map(|p| p.plan_id.as_str()).collect();
    assert_eq!(alpha_ids, vec!["p_a2", "p_a1"]);

    let limited = store.list_plans("alpha", 1).unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].plan_id, "p_a2");

    // Missing environment errors with StateError::NotFound
    let err = store.expire_environment("missing", 300, 300).unwrap_err();
    assert!(matches!(err, StateError::NotFound(_)));

    // Before expiry, s_b1 is pinned; after expiring pr_beta at t=300, s_b1 becomes GC-eligible
    let before: Vec<String> = store
        .find_gc_candidates(0, 300)
        .unwrap()
        .into_iter()
        .map(|s| s.snapshot_id)
        .collect();
    assert!(!before.contains(&"s_b1".to_string()));

    store.expire_environment("pr_beta", 300, 300).unwrap();
    let env_b = store.get_environment("pr_beta").unwrap().unwrap();
    assert_eq!(env_b.expires_at, Some(300));

    let after: Vec<String> = store
        .find_gc_candidates(0, 300)
        .unwrap()
        .into_iter()
        .map(|s| s.snapshot_id)
        .collect();
    assert!(after.contains(&"s_b1".to_string()));
}

#[test]
fn put_snapshot_enriches_stub_without_breaking_interval_fks() {
    let store = SqliteStateStore::open_in_memory().unwrap();
    let stub = SnapshotRecord {
        snapshot_id: "snap_stub".to_string(),
        model_name: "lakehouse.silver.orders".to_string(),
        data_hash: String::new(),
        physical_hash: String::new(),
        meta_hash: String::new(),
        storage_kind: "iceberg".to_string(),
        physical_targets_json: String::new(),
        schema_json: String::new(),
        upstream_ids_json: String::new(),
        created_at: 100,
    };
    store.put_snapshot(&stub).unwrap();

    let iv = TimeInterval::new(1000, 2000).unwrap();
    store
        .record_intervals("snap_stub", "primary", &[iv], "plan_1", 101)
        .unwrap();

    // Upsert full snapshot in place (empty fields preserve existing; non-empty enrich)
    let full = make_snapshot("snap_stub", "lakehouse.silver.orders", 200);
    store.put_snapshot(&full).unwrap();

    let got = store.get_snapshot("snap_stub").unwrap().unwrap();
    assert_eq!(got.data_hash, "d_snap_stub");
    assert_eq!(got.schema_json, "id|BIGINT|false");
    assert_eq!(got.created_at, 100);
    assert_eq!(
        store
            .get_intervals("snap_stub", "primary")
            .unwrap()
            .ranges(),
        &[iv]
    );
}
