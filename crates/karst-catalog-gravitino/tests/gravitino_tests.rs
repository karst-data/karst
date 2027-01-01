use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_catalog_gravitino::{
    parse_json, GravitinoClient, HttpAuth, HttpClient, TableUpdate, TlsConfig, TlsMode,
};
use karst_net::tls::{accept_tls_stream, build_server_config_from_pem};
use karst_semantics::{CanonicalTableRef, DataType, StorageKind, TimestampTz};

struct CapturedRequest {
    method: String,
    path: String,
    auth: Option<String>,
    body: String,
}

struct MockRoute {
    status: u16,
    chunked: bool,
    body: String,
}

fn spawn_mock_http_server(
    routes: Vec<(&str, &str, MockRoute)>,
) -> (String, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http port");
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);

    let route_table: Vec<(String, String, u16, bool, String)> = routes
        .into_iter()
        .map(|(m, p, r)| (m.to_string(), p.to_string(), r.status, r.chunked, r.body))
        .collect();

    thread::spawn(move || {
        for _ in 0..route_table.len().max(1) * 2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let req = read_http_request(&mut stream);
            let matched = route_table
                .iter()
                .find(|(m, p, _, _, _)| *m == req.method && *p == req.path);
            let (status, chunked, body) = match matched {
                Some((_, _, s, c, b)) => (*s, *c, b.as_str()),
                None => (404, false, "{\"error\":\"not found\"}"),
            };
            captured_bg.lock().unwrap().push(req);
            write_http_response(&mut stream, status, chunked, body);
        }
    });

    (format!("http://{addr}"), captured)
}

fn read_http_request(stream: &mut impl Read) -> CapturedRequest {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let head_end;
    loop {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            head_end = raw.len();
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            head_end = pos;
            break;
        }
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut auth = None;
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") {
                auth = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }

    let mut body_bytes = if head_end + 4 <= raw.len() {
        raw[head_end + 4..].to_vec()
    } else {
        Vec::new()
    };
    while body_bytes.len() < content_len {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&buf[..n]);
    }
    body_bytes.truncate(content_len);
    CapturedRequest {
        method,
        path,
        auth,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    }
}

fn write_http_response(stream: &mut impl Write, status: u16, chunked: bool, body: &str) {
    let reason = if status == 200 { "OK" } else { "Not Found" };
    if chunked {
        let mid = body.len() / 2;
        let part1 = &body.as_bytes()[..mid];
        let part2 = &body.as_bytes()[mid..];
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes());
        if !part1.is_empty() {
            let _ = stream.write_all(format!("{:x}\r\n", part1.len()).as_bytes());
            let _ = stream.write_all(part1);
            let _ = stream.write_all(b"\r\n");
        }
        if !part2.is_empty() {
            let _ = stream.write_all(format!("{:x}\r\n", part2.len()).as_bytes());
            let _ = stream.write_all(part2);
            let _ = stream.write_all(b"\r\n");
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    }
    let _ = stream.flush();
}

#[test]
fn gravitino_six_endpoints_and_snapshot_schema() {
    let catalog_json = r#"{
        "code": 0,
        "catalog": {
            "name": "lakehouse",
            "type": "RELATIONAL",
            "provider": "lakehouse-iceberg",
            "properties": {"warehouse": "s3://warehouse/"}
        }
    }"#;
    let tables_list_json = r#"{
        "code": 0,
        "identifiers": [
            {"namespace": ["prod_lake", "lakehouse", "bronze"], "name": "raw_orders"}
        ]
    }"#;
    let table_json = r#"{
        "code": 0,
        "table": {
            "name": "raw_orders",
            "comment": "orders table",
            "columns": [
                {"name": "order_id", "type": "string", "nullable": false},
                {"name": "amount", "type": "decimal(18,2)", "nullable": true},
                {"name": "created_at", "type": "timestamp_tz(6)", "nullable": false},
                {"name": "tags", "type": {"type": "list", "elementType": "string"}, "nullable": true},
                {"name": "attrs", "type": {"type": "map", "keyType": "string", "valueType": "integer"}, "nullable": true},
                {"name": "meta", "type": {"type": "struct", "fields": [{"name": "src", "type": "varchar(64)"}]}, "nullable": true},
                {"name": "payload", "type": "variant", "nullable": true}
            ],
            "partitioning": [
                {"strategy": "day", "fieldName": ["created_at"]}
            ],
            "properties": {"format-version": "2"}
        }
    }"#;
    let tags_json = r#"{
        "code": 0,
        "tags": [
            {"name": "pii"},
            {"name": "tier:bronze"}
        ]
    }"#;
    let iceberg_json = r#"{
        "metadata-location": "s3://warehouse/bronze/raw_orders/metadata/00001.metadata.json",
        "metadata": {
            "format-version": 2,
            "current-snapshot-id": 9007199254740993,
            "current-schema-id": 0,
            "schemas": [{
                "schema-id": 0,
                "fields": [
                    {"id": 1, "name": "order_id", "required": true, "type": "string"},
                    {"id": 2, "name": "amount", "required": false, "type": "decimal(18, 2)"},
                    {"id": 3, "name": "created_at", "required": true, "type": "timestamptz"}
                ]
            }],
            "refs": {
                "main": {"snapshot-id": 9007199254740993, "type": "branch"},
                "pr_42": {"snapshot-id": 9007199254740990, "type": "branch"}
            }
        }
    }"#;
    let put_resp_json = r#"{"code": 0, "table": {"name": "raw_orders"}}"#;

    let (base_url, captured) = spawn_mock_http_server(vec![
        (
            "GET",
            "/api/metalakes/prod_lake/catalogs/lakehouse",
            MockRoute {
                status: 200,
                chunked: false,
                body: catalog_json.to_string(),
            },
        ),
        (
            "GET",
            "/api/metalakes/prod_lake/catalogs/lakehouse/schemas/bronze/tables",
            MockRoute {
                status: 200,
                chunked: true,
                body: tables_list_json.to_string(),
            },
        ),
        (
            "GET",
            "/api/metalakes/prod_lake/catalogs/lakehouse/schemas/bronze/tables/raw_orders",
            MockRoute {
                status: 200,
                chunked: false,
                body: table_json.to_string(),
            },
        ),
        (
            "GET",
            "/api/metalakes/prod_lake/objects/table/lakehouse.bronze.raw_orders/tags?details=true",
            MockRoute {
                status: 200,
                chunked: true,
                body: tags_json.to_string(),
            },
        ),
        (
            "GET",
            "/iceberg/v1/lakehouse/namespaces/bronze/tables/raw_orders",
            MockRoute {
                status: 200,
                chunked: false,
                body: iceberg_json.to_string(),
            },
        ),
        (
            "PUT",
            "/api/metalakes/prod_lake/catalogs/lakehouse/schemas/bronze/tables/raw_orders",
            MockRoute {
                status: 200,
                chunked: false,
                body: put_resp_json.to_string(),
            },
        ),
    ]);

    let client = GravitinoClient::new(&base_url, HttpAuth::Simple("karst_bot".to_string()));
    let iceberg_base = format!("{base_url}/iceberg");

    let snapshot = client
        .snapshot_schema(
            "prod_lake",
            "lakehouse",
            "bronze",
            Some(&iceberg_base),
            Some("lakehouse"),
        )
        .expect("snapshot_schema succeeds");

    let tref = CanonicalTableRef {
        metalake: Some("prod_lake".to_string()),
        catalog: Some("lakehouse".to_string()),
        schema: Some("bronze".to_string()),
        table: "raw_orders".to_string(),
    };
    let meta = snapshot.tables.get(&tref).expect("raw_orders in snapshot");
    assert_eq!(meta.storage, StorageKind::Iceberg);
    // 64-bit Iceberg snapshot ID beyond 2^53 float precision must remain exact:
    assert_eq!(meta.upstream_version.as_deref(), Some("9007199254740993"));
    assert_eq!(meta.partition_keys, vec!["created_at"]);
    assert!(meta.tags.contains("pii"));
    assert!(meta.tags.contains("tier:bronze"));

    assert_eq!(meta.columns[0].field_id, Some(1));
    assert_eq!(
        meta.columns[1].data_type,
        DataType::Decimal {
            precision: 18,
            scale: 2
        }
    );
    assert_eq!(meta.columns[1].field_id, Some(2));
    assert_eq!(
        meta.columns[2].data_type,
        DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Utc
        }
    );
    assert_eq!(meta.columns[2].field_id, Some(3));
    assert_eq!(
        meta.columns[3].data_type,
        DataType::Array(Box::new(DataType::String))
    );
    assert_eq!(
        meta.columns[4].data_type,
        DataType::Map(Box::new(DataType::String), Box::new(DataType::Int))
    );
    assert_eq!(
        meta.columns[5].data_type,
        DataType::Struct(vec![("src".to_string(), DataType::VarChar(64))])
    );
    assert_eq!(meta.columns[6].data_type, DataType::Variant);

    // Endpoint 6 direct check for branches:
    let ice = client
        .get_iceberg_table(&iceberg_base, "lakehouse", "bronze", "raw_orders")
        .unwrap();
    assert_eq!(ice.format_version, Some(2));
    assert_eq!(ice.refs["pr_42"].snapshot_id, 9007199254740990);

    // Endpoint 5: PUT table update push-back:
    client
        .update_table(
            "prod_lake",
            "lakehouse",
            "bronze",
            "raw_orders",
            &[
                TableUpdate::SetProperty {
                    property: "karst.snapshot_id".to_string(),
                    value: "snap_abc".to_string(),
                },
                TableUpdate::UpdateComment("managed by karst".to_string()),
            ],
        )
        .expect("update_table succeeds");

    let log = captured.lock().unwrap();
    // All requests carried Basic auth header for Simple("karst_bot") -> "Basic a2Fyc3RfYm90Og=="
    assert!(log
        .iter()
        .all(|r| r.auth.as_deref() == Some("Basic a2Fyc3RfYm90Og==")));
    let put_req = log.iter().find(|r| r.method == "PUT").unwrap();
    let put_json = parse_json(&put_req.body).unwrap();
    let updates = put_json.get("updates").unwrap().as_array().unwrap();
    assert_eq!(
        updates[0].get("@type").unwrap().as_str(),
        Some("setProperty")
    );
    assert_eq!(
        updates[1].get("@type").unwrap().as_str(),
        Some("updateComment")
    );
}

#[test]
fn push_promotion_metadata_sends_karst_properties_via_put() {
    use karst_catalog_gravitino::PromotionMetadata;

    let (base, captured) = spawn_mock_http_server(vec![(
        "PUT",
        "/api/metalakes/prod_ml/catalogs/lakehouse/schemas/silver/tables/orders",
        MockRoute {
            status: 200,
            chunked: false,
            body: r#"{"code":0}"#.to_string(),
        },
    )]);

    let client = GravitinoClient::new(base, HttpAuth::Bearer("tok".to_string()));
    client
        .push_promotion_metadata(&PromotionMetadata {
            metalake: "prod_ml",
            catalog: "lakehouse",
            schema: "silver",
            table: "orders",
            plan_id: "plan_abc123",
            env_name: "prod",
            env_epoch: 7,
            snapshot_id: "snap_999",
            data_hash: "data_888",
        })
        .expect("push_promotion_metadata succeeds");

    let log = captured.lock().unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].method, "PUT");
    let body = parse_json(&log[0].body).unwrap();
    let updates = body.get("updates").unwrap().as_array().unwrap();
    assert_eq!(updates.len(), 5);
    assert_eq!(
        updates[0].get("property").and_then(|v| v.as_str()),
        Some("karst.env")
    );
    assert_eq!(
        updates[0].get("value").and_then(|v| v.as_str()),
        Some("prod")
    );
    assert_eq!(
        updates[1].get("property").and_then(|v| v.as_str()),
        Some("karst.env_epoch")
    );
    assert_eq!(updates[1].get("value").and_then(|v| v.as_str()), Some("7"));
}

const GRAV_TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBljCCATugAwIBAgIUENaVgTsIg+giM6/NlyEIO7SsQmcwCgYIKoZIzj0EAwIw
GDEWMBQGA1UEAwwNS2Fyc3QgVGVzdCBDQTAeFw0yNjEyMTMyMDIyMTlaFw00NjEy
MDgyMDIyMTlaMBgxFjAUBgNVBAMMDUthcnN0IFRlc3QgQ0EwWTATBgcqhkjOPQIB
BggqhkjOPQMBBwNCAAShU7IYEfKvTnHefNyPYW2IG0pi1TXnPYylnxWp82sKncjZ
zqRurtLfPcyQlMvmSyNjB62KdzEWi3Gp4eV88ngEo2MwYTAdBgNVHQ4EFgQUNauy
YFoWNz3KfoOkZSCD8p19gJwwHwYDVR0jBBgwFoAUNauyYFoWNz3KfoOkZSCD8p19
gJwwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwID
SQAwRgIhAJSw1QdT4cdLMK33Q66fvnUV0b/JDAkbJU0EOY0rN2qSAiEAmBWtSGfe
YFrw0rPBwXYSukl6Jdb/KUU33nchlZi9M5I=
-----END CERTIFICATE-----
";

const GRAV_TEST_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBwDCCAWegAwIBAgIUSU0wAekTjL8shFAp2VM+gsLS9/wwCgYIKoZIzj0EAwIw
GDEWMBQGA1UEAwwNS2Fyc3QgVGVzdCBDQTAeFw0yNjEyMTMyMDIyMTlaFw00NjEy
MDgyMDIyMTlaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49AgEGCCqG
SM49AwEHA0IABErhbBxS/zpmkwv1tQ+vPBqFBeFXUc7q8d5J0NdURvyQRSeFWRqF
Lw+LImz+5Dodg+NXRHZjFQw0dz2Pgj1xUQujgZIwgY8wDAYDVR0TAQH/BAIwADAO
BgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0RBBMwEYIJ
bG9jYWxob3N0hwR/AAABMB0GA1UdDgQWBBRTXPmt3JjtvxDW9lj0QYAY8+2AEjAf
BgNVHSMEGDAWgBQ1q7JgWhY3Pcp+g6RlIIPynX2AnDAKBggqhkjOPQQDAgNHADBE
AiAhfvoyAWNI91Fky1V9zd332YVKf9/0FrbIPZvmtRrBlgIgK9xqVaDOu2WFZeGZ
jBjhLK6OqRnBPV9EyDGHP7P5Xws=
-----END CERTIFICATE-----
";

const GRAV_TEST_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg+DIKg1SaoUkmeLoG
QjCeC2pt0j0mK2iFnUTX24JImCOhRANCAARK4WwcUv86ZpML9bUPrzwahQXhV1HO
6vHeSdDXVEb8kEUnhVkahS8PiyJs/uQ6HYPjV0R2YxUMNHc9j4I9cVEL
-----END PRIVATE KEY-----
";

#[test]
fn gravitino_https_with_oauth2_client_credentials_caches_token() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let ca_path = std::env::temp_dir().join(format!("karst_grav_ca_{nanos}.pem"));
    fs::write(&ca_path, GRAV_TEST_CA_PEM).unwrap();
    let server_cfg = build_server_config_from_pem(GRAV_TEST_CERT_PEM, GRAV_TEST_KEY_PEM).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let token_hits = Arc::new(AtomicUsize::new(0));
    let token_hits_bg = Arc::clone(&token_hits);
    let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let captured_bg = Arc::clone(&captured);

    let srv = thread::spawn(move || {
        // Expect 1 token POST + 2 GET catalog requests = 3 connections
        for _ in 0..3 {
            let (stream, _) = listener.accept().unwrap();
            let mut tls = accept_tls_stream(Arc::clone(&server_cfg), stream).unwrap();
            let req = read_http_request(&mut tls);
            if req.method == "POST" && req.path == "/oauth/token" {
                token_hits_bg.fetch_add(1, Ordering::SeqCst);
                assert!(req.body.contains("grant_type=client_credentials"));
                assert!(req.body.contains("client_id=karst-svc"));
                assert!(req.body.contains("client_secret=super-secret"));
                assert!(req.body.contains("scope=catalog%3Aread"));
                write_http_response(
                    &mut tls,
                    200,
                    false,
                    r#"{"access_token":"oauth_tok_123","expires_in":3600}"#,
                );
            } else {
                write_http_response(
                    &mut tls,
                    200,
                    false,
                    r#"{"catalog":{"name":"lakehouse","type":"relational","provider":"lakehouse-iceberg","properties":{}}}"#,
                );
            }
            captured_bg.lock().unwrap().push(req);
        }
    });

    let base_url = format!("https://{addr}");
    let auth = HttpAuth::OAuth2ClientCredentials {
        token_url: format!("{base_url}/oauth/token"),
        client_id: "karst-svc".to_string(),
        client_secret: "super-secret".to_string(),
        scope: Some("catalog:read".to_string()),
    };
    let tls = TlsConfig {
        mode: TlsMode::VerifyFull,
        ca_cert_path: Some(ca_path.to_string_lossy().to_string()),
        ..TlsConfig::default()
    };

    let client = GravitinoClient::new(&base_url, auth.clone()).with_tls(tls.clone());
    let cat1 = client.get_catalog("prod", "lakehouse").unwrap();
    let cat2 = client.get_catalog("prod", "lakehouse").unwrap();
    assert_eq!(cat1.name, "lakehouse");
    assert_eq!(cat2.name, "lakehouse");
    srv.join().unwrap();

    // OAuth2 token endpoint called only once for two API requests!
    assert_eq!(token_hits.load(Ordering::SeqCst), 1);
    let log = captured.lock().unwrap();
    let api_reqs: Vec<&CapturedRequest> = log.iter().filter(|r| r.method == "GET").collect();
    assert_eq!(api_reqs.len(), 2);
    assert!(api_reqs
        .iter()
        .all(|r| r.auth.as_deref() == Some("Bearer oauth_tok_123")));

    // Verify HttpClient builder works directly too
    let _hc = HttpClient::new(auth).with_tls(tls);
    let _ = fs::remove_file(ca_path);
}

#[test]
fn fast_forward_iceberg_branch_sends_assert_and_set_snapshot_ref() {
    let get_body = r#"{
        "metadata-location": "s3://wh/silver/orders/metadata/00001.metadata.json",
        "metadata": {
            "format-version": 2,
            "current-snapshot-id": 1001,
            "refs": {
                "main": {"snapshot-id": 1001, "type": "branch"},
                "wap_prod": {"snapshot-id": 2002, "type": "branch"}
            }
        }
    }"#
    .to_string();
    let post_body = r#"{
        "metadata-location": "s3://wh/silver/orders/metadata/00002.metadata.json",
        "metadata": {
            "format-version": 2,
            "current-snapshot-id": 2002,
            "refs": {
                "main": {"snapshot-id": 2002, "type": "branch"},
                "wap_prod": {"snapshot-id": 2002, "type": "branch"},
                "wap_prod_epoch_1": {"snapshot-id": 2002, "type": "tag"}
            }
        }
    }"#
    .to_string();

    let (base_url, captured) = spawn_mock_http_server(vec![
        (
            "GET",
            "/v1/lakehouse/namespaces/silver/tables/orders",
            MockRoute {
                status: 200,
                chunked: false,
                body: get_body,
            },
        ),
        (
            "POST",
            "/v1/lakehouse/namespaces/silver/tables/orders",
            MockRoute {
                status: 200,
                chunked: false,
                body: post_body,
            },
        ),
    ]);

    let client = GravitinoClient::new(&base_url, HttpAuth::None);
    let updated = client
        .fast_forward_iceberg_branch(
            &base_url,
            "lakehouse",
            "silver",
            "orders",
            "main",
            "wap_prod",
            Some("wap_prod_epoch_1"),
        )
        .unwrap();

    assert_eq!(updated.current_snapshot_id, Some(2002));
    assert_eq!(
        updated
            .refs
            .get("main")
            .map(|r| (r.snapshot_id, r.ref_type.as_str())),
        Some((2002, "branch"))
    );
    assert_eq!(
        updated
            .refs
            .get("wap_prod_epoch_1")
            .map(|r| (r.snapshot_id, r.ref_type.as_str())),
        Some((2002, "tag"))
    );

    let log = captured.lock().unwrap();
    let post = log
        .iter()
        .find(|r| r.method == "POST")
        .expect("POST request");
    assert!(post.body.contains("assert-ref-snapshot-id"));
    assert!(post.body.contains("\"snapshot-id\":1001"));
    assert!(post.body.contains("set-snapshot-ref"));
    assert!(post.body.contains("\"ref-name\":\"main\""));
    assert!(post.body.contains("\"snapshot-id\":2002"));
    assert!(post.body.contains("\"ref-name\":\"wap_prod_epoch_1\""));
}

#[test]
fn push_metadata_plans_ensures_tags_updates_comments_and_associates_column_tags() {
    use karst_catalog_gravitino::plan_table_metadata_push;
    use karst_semantics::{ColumnMeta, SemanticRelation, TableMeta};
    use std::collections::{BTreeMap, BTreeSet};

    // 1. Verify HTTP 409 TagAlreadyExistsException idempotency on `ensure_tag`.
    let (conflict_url, conflict_log) = spawn_mock_http_server(vec![(
        "POST",
        "/api/metalakes/azra/tags",
        MockRoute {
            status: 409,
            chunked: false,
            body: r#"{"code":1004,"type":"TagAlreadyExistsException","message":"exists"}"#
                .to_string(),
        },
    )]);
    let conflict_client = GravitinoClient::new(&conflict_url, HttpAuth::None);
    conflict_client
        .ensure_tag("azra", "classification:phi", Some("HIPAA PHI"))
        .expect("HTTP 409 must be treated as idempotent success");
    assert_eq!(conflict_log.lock().unwrap().len(), 1);

    // 2. Build a rich TableMeta and verify `plan_table_metadata_push` + `push_metadata_plans`
    //    + `get_table` table comment + `list_column_tags`.
    let mut tmeta = TableMeta {
        table: CanonicalTableRef {
            metalake: Some("azra".to_string()),
            catalog: Some("internal".to_string()),
            schema: Some("tenant_template".to_string()),
            table: "referrals".to_string(),
        },
        storage: StorageKind::DorisInternal,
        columns: vec![
            ColumnMeta {
                name: "patient_mrn".to_string(),
                data_type: DataType::VarChar(64),
                nullable: false,
                comment: Some("Patient MRN".to_string()),
                field_id: None,
            },
            ColumnMeta {
                name: "status".to_string(),
                data_type: DataType::VarChar(32),
                nullable: false,
                comment: Some("Workflow status".to_string()),
                field_id: None,
            },
        ],
        partition_keys: Vec::new(),
        properties: BTreeMap::new(),
        tags: BTreeSet::from(["tier:silver".to_string()]),
        upstream_version: None,
    };
    tmeta.set_comment("Canonical oncology referrals");
    tmeta.set_domain("clinical");
    tmeta.set_relations(&[SemanticRelation {
        column: "patient_mrn".to_string(),
        target_table: "patients".to_string(),
        target_column: "mrn".to_string(),
        cardinality: "N:1".to_string(),
        entity: Some("patient".to_string()),
    }]);
    tmeta.set_column_tags(
        "patient_mrn",
        &BTreeSet::from(["classification:phi".to_string()]),
    );
    tmeta.set_column_enum_values("status", &["ACTIVE".to_string(), "COMPLETED".to_string()]);

    let plan = plan_table_metadata_push("azra", None, None, &tmeta).expect("plan push");
    assert_eq!(
        plan.required_tags(),
        BTreeSet::from(["classification:phi".to_string(), "tier:silver".to_string()])
    );

    let (base_url, captured) = spawn_mock_http_server(vec![
        (
            "POST",
            "/api/metalakes/azra/tags",
            MockRoute {
                status: 200,
                chunked: false,
                body: r#"{"code":0,"tag":{"name":"ok"}}"#.to_string(),
            },
        ),
        (
            "PUT",
            "/api/metalakes/azra/catalogs/internal/schemas/tenant_template/tables/referrals",
            MockRoute {
                status: 200,
                chunked: false,
                body: r#"{"code":0,"table":{"name":"referrals"}}"#.to_string(),
            },
        ),
        (
            "POST",
            "/api/metalakes/azra/objects/table/internal.tenant_template.referrals/tags",
            MockRoute {
                status: 200,
                chunked: false,
                body: r#"{"code":0,"names":["tier:silver"]}"#.to_string(),
            },
        ),
        (
            "POST",
            "/api/metalakes/azra/objects/column/internal.tenant_template.referrals.patient_mrn/tags",
            MockRoute {
                status: 200,
                chunked: false,
                body: r#"{"code":0,"names":["classification:phi"]}"#.to_string(),
            },
        ),
        (
            "GET",
            "/api/metalakes/azra/catalogs/internal/schemas/tenant_template/tables/referrals",
            MockRoute {
                status: 200,
                chunked: false,
                body: r#"{"code":0,"table":{"name":"referrals","comment":"Canonical oncology referrals","columns":[{"name":"patient_mrn","type":"varchar(64)","nullable":false,"comment":"Patient MRN"}],"properties":{"karst.domain":"clinical"}}}"#.to_string(),
            },
        ),
        (
            "GET",
            "/api/metalakes/azra/objects/column/internal.tenant_template.referrals.patient_mrn/tags?details=true",
            MockRoute {
                status: 200,
                chunked: false,
                body: r#"{"code":0,"tags":[{"name":"classification:phi"}]}"#.to_string(),
            },
        ),
    ]);

    let client = GravitinoClient::new(&base_url, HttpAuth::None);
    client
        .push_metadata_plans(&[plan])
        .expect("push_metadata_plans succeeds");

    let fetched = client
        .get_table(
            "azra",
            "internal",
            "tenant_template",
            "referrals",
            StorageKind::DorisInternal,
        )
        .expect("get_table");
    assert_eq!(fetched.comment(), Some("Canonical oncology referrals"));
    assert_eq!(fetched.domain(), Some("clinical"));

    let col_tags = client
        .list_column_tags(
            "azra",
            "internal",
            "tenant_template",
            "referrals",
            "patient_mrn",
        )
        .expect("list_column_tags");
    assert!(col_tags.contains("classification:phi"));

    let log = captured.lock().unwrap();
    let tag_creates: Vec<&CapturedRequest> = log
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/api/metalakes/azra/tags")
        .collect();
    assert_eq!(tag_creates.len(), 2);

    let put_req = log
        .iter()
        .find(|r| r.method == "PUT")
        .expect("PUT table update");
    assert!(put_req.body.contains("\"@type\":\"updateComment\""));
    assert!(put_req
        .body
        .contains("\"newComment\":\"Canonical oncology referrals\""));
    assert!(put_req.body.contains("\"@type\":\"updateColumnComment\""));
    assert!(put_req.body.contains("\"fieldName\":[\"patient_mrn\"]"));
    assert!(put_req.body.contains("\"property\":\"karst.domain\""));
    assert!(put_req.body.contains("\"property\":\"karst.relations\""));
    assert!(put_req
        .body
        .contains("\"property\":\"karst.col.status.enum_values\""));

    let col_tag_post = log
        .iter()
        .find(|r| {
            r.method == "POST"
                && r.path
                    == "/api/metalakes/azra/objects/column/internal.tenant_template.referrals.patient_mrn/tags"
        })
        .expect("POST column tags");
    assert!(col_tag_post
        .body
        .contains("\"tagsToAdd\":[\"classification:phi\"]"));
}

#[test]
fn push_metadata_plans_with_options_diff_409_404_and_truncation() {
    use karst_catalog_gravitino::{
        format_gravitino_type, plan_table_metadata_push_with_options, PlanPushOptions, PushOptions,
    };
    use karst_semantics::{ColumnMeta, TableMeta};

    let long_comment = "A".repeat(300);
    let mut meta = TableMeta {
        table: CanonicalTableRef {
            metalake: Some("azra".to_string()),
            catalog: Some("internal".to_string()),
            schema: Some("tenant_template".to_string()),
            table: "patients".to_string(),
        },
        storage: StorageKind::DorisInternal,
        columns: vec![
            ColumnMeta {
                name: "patient_id".to_string(),
                data_type: DataType::BigInt,
                nullable: false,
                comment: Some(long_comment),
                field_id: None,
            },
            ColumnMeta {
                name: "tags_arr".to_string(),
                data_type: DataType::Array(Box::new(DataType::String)),
                nullable: true,
                comment: None,
                field_id: None,
            },
        ],
        partition_keys: Vec::new(),
        properties: Default::default(),
        tags: ["classification:phi".to_string()].into_iter().collect(),
        upstream_version: None,
    };
    meta.set_comment("Canonical patients table");
    meta.set_domain("clinical-core");
    meta.add_column_tag("patient_id", "classification:phi");

    let plan = plan_table_metadata_push_with_options(
        "azra",
        None,
        None,
        &meta,
        &PlanPushOptions {
            include_schema: true,
            max_column_comment_len: Some(256),
        },
    )
    .expect("plan_with_options");
    assert_eq!(plan.columns.len(), 2);
    assert_eq!(
        plan.columns[0].data_type,
        format_gravitino_type(&DataType::BigInt)
    );
    assert_eq!(
        plan.columns[0].comment.as_ref().unwrap().chars().count(),
        256
    );
    assert!(plan.columns[0].comment.as_ref().unwrap().ends_with("..."));
    let json = plan.to_json_value().to_json_string();
    assert!(json.contains("\"columns\":["));
    assert!(json.contains("\"type\":\"long\""));
    assert!(json.contains("\"type\":\"list\""));

    let mut missing = meta.clone();
    missing.table.table = "unmaterialized".to_string();
    let missing_plan = plan_table_metadata_push_with_options(
        "azra",
        None,
        None,
        &missing,
        &PlanPushOptions::default(),
    )
    .expect("missing plan");

    let trunc_256 = format!("{}...", "A".repeat(253));
    let live_table_json = format!(
        r#"{{"table":{{"name":"patients","comment":"Canonical patients table","properties":{{"karst.domain":"clinical-core"}},"columns":[{{"name":"patient_id","type":"long","nullable":false,"comment":"{trunc_256}"}},{{"name":"tags_arr","type":{{"type":"list","elementType":"string","containsNull":true}},"nullable":true}}]}}}}"#
    );

    let (base_url, captured) = spawn_mock_http_server(vec![
        (
            "POST",
            "/api/metalakes/azra/tags",
            MockRoute {
                status: 409,
                chunked: false,
                body: r#"{"code":1001,"type":"TagAlreadyExistsException"}"#.to_string(),
            },
        ),
        (
            "GET",
            "/api/metalakes/azra/catalogs/internal/schemas/tenant_template/tables/patients",
            MockRoute {
                status: 200,
                chunked: false,
                body: live_table_json,
            },
        ),
        (
            "GET",
            "/api/metalakes/azra/objects/table/internal.tenant_template.patients/tags?details=true",
            MockRoute {
                status: 200,
                chunked: false,
                body: r#"{"tags":[{"name":"classification:phi"}]}"#.to_string(),
            },
        ),
        (
            "GET",
            "/api/metalakes/azra/objects/column/internal.tenant_template.patients.patient_id/tags?details=true",
            MockRoute {
                status: 200,
                chunked: false,
                body: r#"{"tags":[{"name":"classification:phi"}]}"#.to_string(),
            },
        ),
        (
            "GET",
            "/api/metalakes/azra/catalogs/internal/schemas/tenant_template/tables/unmaterialized",
            MockRoute {
                status: 404,
                chunked: false,
                body: r#"{"code":1003,"type":"NoSuchTableException"}"#.to_string(),
            },
        ),
    ]);

    let client = GravitinoClient::new(base_url, HttpAuth::Simple("karst-catalog-sync".to_string()));
    // Associate returning 409 must be treated as idempotent success.
    let (url_409, _) = spawn_mock_http_server(vec![(
        "POST",
        "/api/metalakes/azra/objects/table/internal.tenant_template.patients/tags",
        MockRoute {
            status: 409,
            chunked: false,
            body: r#"{"type":"TagAlreadyAssociatedException"}"#.to_string(),
        },
    )]);
    GravitinoClient::new(url_409, HttpAuth::None)
        .associate_object_tags(
            "azra",
            "table",
            "internal.tenant_template.patients",
            &["classification:phi".to_string()],
            &[],
        )
        .expect("409 on associate_object_tags should be idempotent");

    let summary = client
        .push_metadata_plans_with_options(
            &[plan, missing_plan],
            &PushOptions {
                diff: true,
                ignore_missing: true,
                max_column_comment_len: Some(256),
            },
        )
        .expect("push with options");
    assert_eq!(summary.tables_updated, 0);
    assert_eq!(summary.tables_unchanged, 1);
    assert_eq!(summary.tags_added, 0);
    assert_eq!(summary.skipped_missing, 1);
    assert_eq!(summary.tags_created, 0);

    let log = captured.lock().unwrap();
    assert!(
        log.iter().all(|r| r.method != "PUT"),
        "expected zero PUT calls when live table matches plan"
    );
}
