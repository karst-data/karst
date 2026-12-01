use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use karst_catalog_gravitino::{parse_json, GravitinoClient, HttpAuth, TableUpdate};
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

fn read_http_request(stream: &mut TcpStream) -> CapturedRequest {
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

fn write_http_response(stream: &mut TcpStream, status: u16, chunked: bool, body: &str) {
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
