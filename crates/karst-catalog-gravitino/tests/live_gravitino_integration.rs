use karst_catalog_gravitino::{GravitinoClient, HttpAuth, PromotionMetadata};

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_gravitino_catalog_sync_promotion_metadata_and_iceberg_wap() {
    let base_url = std::env::var("KARST_TEST_GRAVITINO_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8090".to_string());
    let iceberg_url = std::env::var("KARST_TEST_ICEBERG_REST_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:9001".to_string());
    let metalake = std::env::var("KARST_TEST_METALAKE").unwrap_or_else(|_| "karst_it".to_string());
    let catalog = std::env::var("KARST_TEST_CATALOG").unwrap_or_else(|_| "lakehouse".to_string());
    let schema = std::env::var("KARST_TEST_SCHEMA").unwrap_or_else(|_| "silver".to_string());

    let client = GravitinoClient::new(&base_url, HttpAuth::None);
    let cat_info = client
        .get_catalog(&metalake, &catalog)
        .expect("get live Gravitino catalog");
    assert_eq!(cat_info.name, catalog);

    let tables = client
        .list_tables(&metalake, &catalog, &schema)
        .expect("list live Gravitino tables");
    let snap = client
        .snapshot_schema(&metalake, &catalog, &schema, Some(&iceberg_url), None)
        .expect("snapshot live Gravitino schema");
    assert_eq!(snap.tables.len(), tables.len());

    if let Some(first_table) = tables.first() {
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
}
