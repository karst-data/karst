use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_state::{
    parse_utc_timestamp, EnvBindingRecord, PgConfig, PlanRecord, PostgresStateStore,
    SnapshotRecord, StateError, StateStore, TimeInterval,
};

fn live_pg_url() -> String {
    if let Ok(url) = std::env::var("KARST_TEST_PG_URL") {
        if !url.trim().is_empty() {
            return url;
        }
    }
    let ca_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../integration/.certs/ca.crt");
    if ca_path.exists() {
        format!(
            "postgresql://karst:karst@127.0.0.1:5432/karst?sslmode=verify-ca&sslrootcert={}",
            ca_path.display()
        )
    } else {
        "postgresql://karst:karst@127.0.0.1:5432/karst?sslmode=require".to_string()
    }
}

fn unique_suffix() -> u128 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    nanos ^ u128::from(std::process::id())
}

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_postgres_scram_sha256_tls_migrations_and_epoch_fencing() {
    let url = live_pg_url();
    let cfg = PgConfig::from_url(&url).expect("parse live PG url");
    let store = PostgresStateStore::connect(&cfg).expect("connect to live Postgres via TLS+SCRAM");

    let run_id = unique_suffix();
    let env_name = format!("it_pg_env_{run_id}");
    let model_name = format!("it_ml.lakehouse.silver.orders_{run_id}");
    let snap_v1 = format!("snap_v1_{run_id}");
    let snap_v2 = format!("snap_v2_{run_id}");
    let now_ts = 1_793_404_800;

    store
        .put_snapshot(&SnapshotRecord {
            snapshot_id: snap_v1.clone(),
            model_name: model_name.clone(),
            data_hash: "dh1".to_string(),
            physical_hash: "ph1".to_string(),
            meta_hash: "mh1".to_string(),
            storage_kind: "hybrid_tiered".to_string(),
            physical_targets_json:
                "hot:doris:internal.it.orders_hot,cold:iceberg:iceberg.it.orders_cold".to_string(),
            schema_json: "order_id|BIGINT|false\nts|DATETIME(6)|false".to_string(),
            upstream_ids_json: String::new(),
            created_at: now_ts,
        })
        .expect("put snap_v1");

    let header_sql = "MODEL (name lakehouse.silver.orders, kind FULL, storage DORIS (key DUPLICATE (order_id), distributed_by HASH(order_id) BUCKETS 4));";
    store
        .set_snapshot_storage_header(&snap_v1, header_sql)
        .expect("set storage header");
    assert_eq!(
        store
            .get_snapshot_storage_header(&snap_v1)
            .expect("get storage header")
            .as_deref(),
        Some(header_sql)
    );

    let d1 = parse_utc_timestamp("2026-10-01 00:00:00").unwrap();
    let d2 = parse_utc_timestamp("2026-10-02 00:00:00").unwrap();
    let d3 = parse_utc_timestamp("2026-10-03 00:00:00").unwrap();
    let iv_hot = TimeInterval::new(d1, d3).unwrap();
    let iv_cold_partial = TimeInterval::new(d1, d2).unwrap();
    let iv_cold_full = TimeInterval::new(d1, d3).unwrap();

    let plan1 = format!("plan_1_{run_id}");
    store
        .record_plan(&PlanRecord {
            plan_id: plan1.clone(),
            env_name: env_name.clone(),
            base_env_epoch: 0,
            status: "applied".to_string(),
            plan_json: "{}".to_string(),
            catalog_snapshot_json: "{}".to_string(),
            temporal_workflow_id: None,
            created_at: now_ts,
            completed_at: Some(now_ts),
        })
        .expect("record plan1");

    store
        .record_intervals(&snap_v1, "hot", &[iv_hot], &plan1, now_ts)
        .expect("record hot interval");
    store
        .record_intervals(&snap_v1, "cold", &[iv_cold_partial], &plan1, now_ts)
        .expect("record partial cold interval");

    let cutoff = parse_utc_timestamp("2026-10-02 00:00:00").unwrap();
    let epoch1 = store
        .promote_environment(
            &env_name,
            0,
            &plan1,
            &[EnvBindingRecord {
                env_name: env_name.clone(),
                model_name: model_name.clone(),
                snapshot_id: snap_v1.clone(),
                virtual_ref: format!("lakehouse.{env_name}_silver.orders"),
                view_cutoff_ts: Some(cutoff),
            }],
            None,
            now_ts,
        )
        .expect("promote env epoch 0 -> 1");
    assert_eq!(epoch1, 1);

    // Optimistic epoch fencing rejects stale expected epoch
    let err = store
        .promote_environment(&env_name, 0, &plan1, &[], None, now_ts)
        .expect_err("stale epoch must be rejected");
    assert!(matches!(
        err,
        StateError::EpochMismatch {
            expected: 0,
            actual: 1,
            ..
        }
    ));

    // Hot eviction beyond view_cutoff_ts / cold coverage must fail watermark invariant
    let evict_err = store
        .can_evict_hot_partitions(&env_name, &model_name, d3)
        .expect_err("evicting beyond view_cutoff_ts/cold coverage must fail");
    assert!(matches!(evict_err, StateError::WatermarkViolation(_)));

    // Evicting up to current view_cutoff_ts (`d2`) covered by cold `[d1, d2)` succeeds
    store
        .can_evict_hot_partitions(&env_name, &model_name, d2)
        .expect("eviction within view_cutoff_ts and cold coverage succeeds");

    // Promote view_cutoff_ts to `d3` and cover cold `[d1, d3)` -> eviction up to `d3` succeeds
    store
        .record_intervals(&snap_v1, "cold", &[iv_cold_full], &plan1, now_ts)
        .expect("record full cold interval");
    let epoch2 = store
        .promote_environment(
            &env_name,
            epoch1,
            &plan1,
            &[EnvBindingRecord {
                env_name: env_name.clone(),
                model_name: model_name.clone(),
                snapshot_id: snap_v1.clone(),
                virtual_ref: format!("lakehouse.{env_name}_silver.orders"),
                view_cutoff_ts: Some(d3),
            }],
            None,
            now_ts + 1,
        )
        .expect("promote cutoff d3");
    assert_eq!(epoch2, 2);
    store
        .can_evict_hot_partitions(&env_name, &model_name, d3)
        .expect("eviction within updated view_cutoff_ts and cold coverage succeeds");

    // Verify snap_v2 carry-forward + v2 metadata
    store
        .put_snapshot(&SnapshotRecord {
            snapshot_id: snap_v2.clone(),
            model_name,
            data_hash: "dh2".to_string(),
            physical_hash: "ph1".to_string(),
            meta_hash: "mh1".to_string(),
            storage_kind: "hybrid_tiered".to_string(),
            physical_targets_json:
                "hot:doris:internal.it.orders_hot,cold:iceberg:iceberg.it.orders_cold".to_string(),
            schema_json: "order_id|BIGINT|false\nts|DATETIME(6)|false".to_string(),
            upstream_ids_json: String::new(),
            created_at: now_ts + 1,
        })
        .expect("put snap_v2");
    store
        .set_snapshot_change_meta(&snap_v2, "forward_only", Some(&snap_v1))
        .expect("set v2 meta");
    assert_eq!(
        store
            .get_snapshot_change_meta(&snap_v2)
            .expect("get v2 meta"),
        (Some("forward_only".to_string()), Some(snap_v1.clone()))
    );
    let carried = store
        .carry_forward_intervals(&snap_v1, &snap_v2, "hot", &plan1, now_ts + 1)
        .expect("carry forward intervals");
    assert_eq!(carried, 1);
    assert_eq!(
        store
            .get_intervals(&snap_v2, "hot")
            .expect("get carried intervals")
            .ranges(),
        &[iv_hot]
    );
}
