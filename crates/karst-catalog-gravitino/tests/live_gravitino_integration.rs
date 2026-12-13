use karst_catalog_gravitino::{GravitinoClient, HttpAuth, HttpClient, PromotionMetadata};

fn post_idempotent(http: &HttpClient, url: &str, json_body: &str) {
    let resp = http
        .request(
            "POST",
            url,
            &[("Content-Type", "application/json")],
            Some(json_body.as_bytes()),
        )
        .unwrap_or_else(|e| panic!("POST `{url}` failed: {e}"));
    if resp.status >= 400 && resp.status != 409 {
        panic!(
            "POST `{url}` returned HTTP {}: {}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        );
    }
}

fn ensure_gravitino_fixture(base_url: &str, metalake: &str, catalog: &str, schema: &str) {
    let base = base_url.trim_end_matches('/');
    let http = HttpClient::new(HttpAuth::None);

    let ml_body =
        format!(r#"{{"name":"{metalake}","comment":"karst live integration","properties":{{}}}}"#);
    post_idempotent(&http, &format!("{base}/api/metalakes"), &ml_body);

    let iceberg_internal_uri = std::env::var("KARST_TEST_GRAVITINO_ICEBERG_INTERNAL_URI")
        .unwrap_or_else(|_| "http://gravitino-iceberg-rest:9001/iceberg".to_string());
    let cat_body = format!(
        r#"{{"name":"{catalog}","type":"RELATIONAL","provider":"lakehouse-iceberg","comment":"karst integration iceberg","properties":{{"catalog-backend":"rest","uri":"{iceberg_internal_uri}"}}}}"#
    );
    post_idempotent(
        &http,
        &format!("{base}/api/metalakes/{metalake}/catalogs"),
        &cat_body,
    );

    let sch_body = format!(r#"{{"name":"{schema}","comment":"silver schema","properties":{{}}}}"#);
    post_idempotent(
        &http,
        &format!("{base}/api/metalakes/{metalake}/catalogs/{catalog}/schemas"),
        &sch_body,
    );

    let tbl_body = r#"{"name":"orders","comment":"orders table","columns":[{"name":"id","type":"long","nullable":false},{"name":"amount","type":"double","nullable":true}],"properties":{}}"#;
    post_idempotent(
        &http,
        &format!("{base}/api/metalakes/{metalake}/catalogs/{catalog}/schemas/{schema}/tables"),
        tbl_body,
    );
}

fn unique_id() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1)
        ^ u128::from(std::process::id())
}

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_gravitino_catalog_sync_promotion_metadata_and_iceberg_wap() {
    let uid = unique_id();
    let base_url = std::env::var("KARST_TEST_GRAVITINO_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8090".to_string());
    let iceberg_url = std::env::var("KARST_TEST_ICEBERG_REST_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:9001/iceberg".to_string());
    let metalake =
        std::env::var("KARST_TEST_METALAKE").unwrap_or_else(|_| format!("karst_it_{uid}"));
    let catalog =
        std::env::var("KARST_TEST_CATALOG").unwrap_or_else(|_| format!("lakehouse_{uid}"));
    let schema = std::env::var("KARST_TEST_SCHEMA").unwrap_or_else(|_| format!("silver_{uid}"));

    ensure_gravitino_fixture(&base_url, &metalake, &catalog, &schema);

    let client = GravitinoClient::new(&base_url, HttpAuth::None);
    let cat_info = client
        .get_catalog(&metalake, &catalog)
        .expect("get live Gravitino catalog");
    assert_eq!(cat_info.name, catalog);

    let tables = client
        .list_tables(&metalake, &catalog, &schema)
        .expect("list live Gravitino tables");
    assert!(
        !tables.is_empty(),
        "expected at least one table in `{schema}`"
    );

    let snap = client
        .snapshot_schema(&metalake, &catalog, &schema, Some(&iceberg_url), None)
        .expect("snapshot live Gravitino schema");
    assert_eq!(snap.tables.len(), tables.len());

    let first_table = &tables[0];
    client
        .push_promotion_metadata(&PromotionMetadata {
            metalake: &metalake,
            catalog: &catalog,
            schema: &schema,
            table: first_table,
            plan_id: "plan_it_live",
            env_name: "prod",
            env_epoch: 1,
            snapshot_id: "snap_it_live",
            data_hash: "dh_it_live",
        })
        .expect("push promotion metadata to live Gravitino");

    if let Ok(wap_branch) = std::env::var("KARST_TEST_WAP_BRANCH") {
        if !wap_branch.trim().is_empty() {
            let ice_snap = client
                .get_iceberg_table(&iceberg_url, "", &schema, first_table)
                .expect("get live Iceberg table");
            assert!(ice_snap.format_version.is_some());
            let ff = client
                .fast_forward_iceberg_branch(
                    &iceberg_url,
                    "",
                    &schema,
                    first_table,
                    "main",
                    &wap_branch,
                    Some("karst_it_rollback"),
                )
                .expect("fast forward live Iceberg WAP branch");
            assert!(ff.refs.contains_key("main"));
        }
    }
}
