use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use karst_state::{
    md5_hex, EnvBindingRecord, PgConfig, PostgresStateStore, SnapshotRecord, StateError, StateStore,
};

fn write_pg_msg(stream: &mut TcpStream, tag: u8, payload: &[u8]) {
    let len = (4 + payload.len()) as i32;
    stream.write_all(&[tag]).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(payload).unwrap();
}

fn read_pg_startup(stream: &mut TcpStream) -> Vec<u8> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).unwrap();
    let len = i32::from_be_bytes(len_buf) as usize;
    let mut rest = vec![0u8; len - 4];
    stream.read_exact(&mut rest).unwrap();
    rest
}

fn read_pg_frontend_msg(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).unwrap();
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut payload = vec![0u8; len - 4];
    stream.read_exact(&mut payload).unwrap();
    (hdr[0], payload)
}

fn send_pg_rows(stream: &mut TcpStream, cols: &[&str], rows: &[Vec<Option<&str>>]) {
    let mut td = Vec::new();
    td.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for col in cols {
        td.extend_from_slice(col.as_bytes());
        td.push(0);
        td.extend_from_slice(&[0u8; 18]);
    }
    write_pg_msg(stream, b'T', &td);

    for row in rows {
        let mut dr = Vec::new();
        dr.extend_from_slice(&(row.len() as i16).to_be_bytes());
        for cell in row {
            match cell {
                None => dr.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(s) => {
                    dr.extend_from_slice(&(s.len() as i32).to_be_bytes());
                    dr.extend_from_slice(s.as_bytes());
                }
            }
        }
        write_pg_msg(stream, b'D', &dr);
    }

    write_pg_msg(stream, b'C', b"SELECT 1\0");
    write_pg_msg(stream, b'Z', b"I");
    stream.flush().unwrap();
}

#[test]
fn md5_rfc1321_vector() {
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
}

#[test]
fn postgres_wire_md5_auth_snapshot_and_epoch_fencing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let queries_bg = Arc::clone(&queries);

    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let startup = read_pg_startup(&mut stream);
        assert_eq!(&startup[0..4], &196_608i32.to_be_bytes());

        // Send AuthenticationMD5Password with salt [1, 2, 3, 4]
        let salt = [1u8, 2, 3, 4];
        let mut auth = Vec::new();
        auth.extend_from_slice(&5i32.to_be_bytes());
        auth.extend_from_slice(&salt);
        write_pg_msg(&mut stream, b'R', &auth);
        stream.flush().unwrap();

        let (tag, pw_payload) = read_pg_frontend_msg(&mut stream);
        assert_eq!(tag, b'p');
        let got_pw = String::from_utf8_lossy(&pw_payload[..pw_payload.len() - 1]).to_string();
        let inner = md5_hex(b"pg_secretkarst_user");
        let mut second = inner.as_bytes().to_vec();
        second.extend_from_slice(&salt);
        let expected_pw = format!("md5{}", md5_hex(&second));
        assert_eq!(got_pw, expected_pw);

        write_pg_msg(&mut stream, b'R', &0i32.to_be_bytes());
        write_pg_msg(&mut stream, b'Z', b"I");
        stream.flush().unwrap();

        let mut seen_tags = BTreeSet::new();
        for _ in 0..8 {
            let Ok((q_tag, q_payload)) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    read_pg_frontend_msg(&mut stream)
                }))
            else {
                break;
            };
            seen_tags.insert(q_tag);
            assert_eq!(q_tag, b'Q');
            let sql = String::from_utf8_lossy(&q_payload[..q_payload.len() - 1]).to_string();
            queries_bg.lock().unwrap().push(sql.clone());

            if sql.contains("FROM snapshots WHERE") {
                send_pg_rows(
                    &mut stream,
                    &[
                        "snapshot_id",
                        "model_name",
                        "data_hash",
                        "physical_hash",
                        "meta_hash",
                        "storage_kind",
                        "physical_targets_json",
                        "schema_json",
                        "upstream_ids_json",
                        "created_at",
                    ],
                    &[vec![
                        Some("snap_123"),
                        Some("lakehouse.silver.orders"),
                        Some("d1"),
                        Some("p1"),
                        Some("m1"),
                        Some("iceberg"),
                        Some("[]"),
                        Some("order_id|BIGINT|false"),
                        Some(""),
                        Some("1793404800"),
                    ]],
                );
            } else if sql.contains("SELECT env_epoch FROM environments") {
                send_pg_rows(&mut stream, &["env_epoch"], &[vec![Some("5")]]);
            } else {
                write_pg_msg(&mut stream, b'C', b"OK\0");
                write_pg_msg(&mut stream, b'Z', b"I");
                stream.flush().unwrap();
            }
            if sql == "ROLLBACK" {
                break;
            }
        }
    });

    let cfg = PgConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "karst_user".to_string(),
        password: "pg_secret".to_string(),
        database: "karst_state".to_string(),
        timeout_secs: 5,
    };

    let store = PostgresStateStore::connect(&cfg).expect("connects to mock Postgres");
    store
        .put_snapshot(&SnapshotRecord {
            snapshot_id: "snap_123".to_string(),
            model_name: "lakehouse.silver.orders".to_string(),
            data_hash: "d1".to_string(),
            physical_hash: "p1".to_string(),
            meta_hash: "m1".to_string(),
            storage_kind: "iceberg".to_string(),
            physical_targets_json: "[]".to_string(),
            schema_json: "order_id|BIGINT|false".to_string(),
            upstream_ids_json: String::new(),
            created_at: 1_793_404_800,
        })
        .unwrap();

    let fetched = store.get_snapshot("snap_123").unwrap().unwrap();
    assert_eq!(fetched.model_name, "lakehouse.silver.orders");
    assert_eq!(fetched.created_at, 1_793_404_800);

    // Promote with stale expected_epoch=1 when server holds 5 -> triggers ROLLBACK + EpochMismatch
    let err = store
        .promote_environment(
            "prod",
            1,
            "plan_1",
            &[EnvBindingRecord {
                env_name: "prod".to_string(),
                model_name: "lakehouse.silver.orders".to_string(),
                snapshot_id: "snap_123".to_string(),
                virtual_ref: "prod.orders".to_string(),
                view_cutoff_ts: None,
            }],
            None,
            1_793_404_900,
        )
        .unwrap_err();
    assert_eq!(
        err,
        StateError::EpochMismatch {
            env: "prod".to_string(),
            expected: 1,
            actual: 5
        }
    );

    srv.join().unwrap();
    let log = queries.lock().unwrap();
    assert!(log.iter().any(|s| s == "BEGIN"));
    assert!(log.iter().any(|s| s == "ROLLBACK"));
}
