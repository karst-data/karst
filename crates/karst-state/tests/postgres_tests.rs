use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_net::crypto::{base64_decode, base64_encode, hmac_sha256, pbkdf2_hmac_sha256, sha256};
use karst_net::tls::{accept_tls_stream, build_server_config_from_pem};
use karst_state::{
    md5_hex, EnvBindingRecord, PgConfig, PgConn, PostgresStateStore, SnapshotRecord, StateError,
    StateStore, TlsConfig, TlsMode, CURRENT_SCHEMA_VERSION,
};

fn write_pg_msg(stream: &mut impl Write, tag: u8, payload: &[u8]) {
    let len = (4 + payload.len()) as i32;
    stream.write_all(&[tag]).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(payload).unwrap();
}

fn read_pg_startup(stream: &mut impl Read) -> Vec<u8> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).unwrap();
    let len = i32::from_be_bytes(len_buf) as usize;
    let mut rest = vec![0u8; len - 4];
    stream.read_exact(&mut rest).unwrap();
    rest
}

fn read_pg_frontend_msg(stream: &mut impl Read) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr).unwrap();
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    let mut payload = vec![0u8; len - 4];
    stream.read_exact(&mut payload).unwrap();
    (hdr[0], payload)
}

fn send_pg_rows(stream: &mut impl Write, cols: &[&str], rows: &[Vec<Option<&str>>]) {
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
        ..PgConfig::default()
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

#[test]
fn pg_config_from_url_parses_defaults_credentials_and_errors() {
    let full = PgConfig::from_url(
        "postgresql://karst_user:p%40ss%3Aword@db.internal:15432/karst_prod?sslmode=disable&connect_timeout=7",
    )
    .expect("parses full postgresql URL");
    assert_eq!(full.host, "db.internal");
    assert_eq!(full.port, 15432);
    assert_eq!(full.user, "karst_user");
    assert_eq!(full.password, "p@ss:word");
    assert_eq!(full.database, "karst_prod");
    assert_eq!(full.timeout_secs, 7);

    let defaults = PgConfig::from_url("postgres://localhost").expect("parses minimal postgres URL");
    assert_eq!(defaults.host, "localhost");
    assert_eq!(defaults.port, 5432);
    assert_eq!(defaults.user, "postgres");
    assert_eq!(defaults.password, "");
    assert_eq!(defaults.database, "karst");
    assert_eq!(defaults.timeout_secs, 30);

    assert!(PgConfig::from_url("mysql://localhost/karst").is_err());
    assert!(PgConfig::from_url("postgres:///karst").is_err());
    assert!(PgConfig::from_url("postgres://localhost:notaport/karst").is_err());
    assert!(PgConfig::from_url("postgres://localhost/karst?connect_timeout=abc").is_err());
}

#[test]
fn open_state_store_routes_sqlite_and_postgres_urls() {
    let tmp =
        std::env::temp_dir().join(format!("karst_open_state_store_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let sqlite =
        karst_state::open_state_store(tmp.to_str().unwrap()).expect("opens SQLite via path");
    assert!(sqlite.get_environment("dev").unwrap().is_none());
    drop(sqlite);
    let _ = std::fs::remove_file(&tmp);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_pg_startup(&mut stream);
        write_pg_msg(&mut stream, b'R', &0i32.to_be_bytes());
        write_pg_msg(&mut stream, b'Z', b"I");
        stream.flush().unwrap();

        for _ in 0..2 {
            let Ok((tag, payload)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                read_pg_frontend_msg(&mut stream)
            })) else {
                break;
            };
            assert_eq!(tag, b'Q');
            let sql = String::from_utf8_lossy(&payload[..payload.len() - 1]).to_string();
            if sql.contains("SELECT env_name") {
                send_pg_rows(
                    &mut stream,
                    &[
                        "env_name",
                        "env_epoch",
                        "active_plan_id",
                        "expires_at",
                        "updated_at",
                    ],
                    &[],
                );
            } else {
                write_pg_msg(&mut stream, b'C', b"OK\0");
                write_pg_msg(&mut stream, b'Z', b"I");
                stream.flush().unwrap();
            }
        }
    });

    let pg_url = format!("postgres://karst_user@{}:{}/karst", addr.ip(), addr.port());
    let pg_store = karst_state::open_state_store(&pg_url).expect("opens Postgres via URL");
    assert!(pg_store.get_environment("dev").unwrap().is_none());
    drop(pg_store);
    srv.join().unwrap();
}

const PG_TEST_CA_PEM: &str = "\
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

const PG_TEST_CERT_PEM: &str = "\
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

const PG_TEST_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg+DIKg1SaoUkmeLoG
QjCeC2pt0j0mK2iFnUTX24JImCOhRANCAARK4WwcUv86ZpML9bUPrzwahQXhV1HO
6vHeSdDXVEb8kEUnhVkahS8PiyJs/uQ6HYPjV0R2YxUMNHc9j4I9cVEL
-----END PRIVATE KEY-----
";

#[test]
fn pg_config_from_url_parses_tls_options() {
    let cfg = PgConfig::from_url(
        "postgres://karst:secret@pg.internal:5432/karst_db?sslmode=verify-full&sslrootcert=%2Fetc%2Fssl%2Fca.pem&sslcert=%2Fetc%2Fssl%2Fclient.pem&sslkey=%2Fetc%2Fssl%2Fclient.key&sslservername=pg.internal",
    )
    .expect("parse TLS query params");
    assert_eq!(cfg.tls.mode, TlsMode::VerifyFull);
    assert_eq!(cfg.tls.ca_cert_path.as_deref(), Some("/etc/ssl/ca.pem"));
    assert_eq!(
        cfg.tls.client_cert_path.as_deref(),
        Some("/etc/ssl/client.pem")
    );
    assert_eq!(
        cfg.tls.client_key_path.as_deref(),
        Some("/etc/ssl/client.key")
    );
    assert_eq!(cfg.tls.server_name.as_deref(), Some("pg.internal"));
    assert!(PgConfig::from_url("postgres://pg.internal/karst?sslmode=invalid").is_err());
}

fn run_mock_scram_exchange(
    stream: &mut (impl Read + Write),
    password: &str,
    forge_server_sig: bool,
) {
    let _startup = read_pg_startup(stream);

    // AuthenticationSASL (10): SCRAM-SHA-256\0\0
    let mut sasl_start = Vec::new();
    sasl_start.extend_from_slice(&10i32.to_be_bytes());
    sasl_start.extend_from_slice(b"SCRAM-SHA-256\0\0");
    write_pg_msg(stream, b'R', &sasl_start);
    stream.flush().unwrap();

    // Read SASLInitialResponse
    let (tag, init_payload) = read_pg_frontend_msg(stream);
    assert_eq!(tag, b'p');
    let nul_pos = init_payload.iter().position(|&b| b == 0).unwrap();
    assert_eq!(&init_payload[..nul_pos], b"SCRAM-SHA-256");
    let msg_len = i32::from_be_bytes([
        init_payload[nul_pos + 1],
        init_payload[nul_pos + 2],
        init_payload[nul_pos + 3],
        init_payload[nul_pos + 4],
    ]) as usize;
    let client_first = std::str::from_utf8(&init_payload[nul_pos + 5..nul_pos + 5 + msg_len])
        .unwrap()
        .to_string();
    let client_first_bare = client_first.strip_prefix("n,,").unwrap();
    let client_nonce = client_first_bare
        .split(',')
        .find_map(|p| p.strip_prefix("r="))
        .unwrap();

    let server_nonce = format!("{client_nonce}srv_nonce_xyz");
    let salt = b"karst-scram-salt";
    let salt_b64 = base64_encode(salt);
    let iterations = 64u32;
    let server_first = format!("r={server_nonce},s={salt_b64},i={iterations}");

    let mut sasl_cont = Vec::new();
    sasl_cont.extend_from_slice(&11i32.to_be_bytes());
    sasl_cont.extend_from_slice(server_first.as_bytes());
    write_pg_msg(stream, b'R', &sasl_cont);
    stream.flush().unwrap();

    // Read SASLResponse (client-final-message)
    let (tag2, final_payload) = read_pg_frontend_msg(stream);
    assert_eq!(tag2, b'p');
    let client_final = std::str::from_utf8(&final_payload).unwrap();
    let proof_b64 = client_final
        .split(',')
        .find_map(|p| p.strip_prefix("p="))
        .unwrap();
    let client_final_no_proof = format!("c=biws,r={server_nonce}");
    let auth_msg = format!("{client_first_bare},{server_first},{client_final_no_proof}");

    let salted = pbkdf2_hmac_sha256(password.as_bytes(), salt, iterations);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = sha256(&client_key);
    let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
    let got_proof = base64_decode(proof_b64).unwrap();
    let mut recovered_key = [0u8; 32];
    for i in 0..32 {
        recovered_key[i] = got_proof[i] ^ client_sig[i];
    }
    assert_eq!(sha256(&recovered_key), stored_key);

    let server_key = hmac_sha256(&salted, b"Server Key");
    let mut server_sig = hmac_sha256(&server_key, auth_msg.as_bytes());
    if forge_server_sig {
        server_sig[0] ^= 0xff;
    }
    let server_final = format!("v={}", base64_encode(&server_sig));
    let mut sasl_final = Vec::new();
    sasl_final.extend_from_slice(&12i32.to_be_bytes());
    sasl_final.extend_from_slice(server_final.as_bytes());
    write_pg_msg(stream, b'R', &sasl_final);
    if !forge_server_sig {
        write_pg_msg(stream, b'R', &0i32.to_be_bytes());
        write_pg_msg(stream, b'Z', b"I");
    }
    stream.flush().unwrap();
}

#[test]
fn postgres_wire_scram_sha256_auth_and_sig_verification() {
    // 1. Valid SCRAM-SHA-256 + schema_version query
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        run_mock_scram_exchange(&mut stream, "scram_pw!", false);
        for _ in 0..2 {
            let Ok((tag, payload)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                read_pg_frontend_msg(&mut stream)
            })) else {
                break;
            };
            assert_eq!(tag, b'Q');
            let sql = String::from_utf8_lossy(&payload[..payload.len() - 1]).to_string();
            if sql.contains("karst_schema_migrations") && sql.starts_with("SELECT") {
                send_pg_rows(&mut stream, &["version"], &[vec![Some("2")]]);
            } else {
                write_pg_msg(&mut stream, b'C', b"OK\0");
                write_pg_msg(&mut stream, b'Z', b"I");
                stream.flush().unwrap();
            }
        }
    });

    let cfg = PgConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "karst_user".to_string(),
        password: "scram_pw!".to_string(),
        database: "karst".to_string(),
        timeout_secs: 5,
        ..PgConfig::default()
    };
    let store = PostgresStateStore::connect(&cfg).expect("SCRAM-SHA-256 connect");
    assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
    drop(store);
    srv.join().unwrap();

    // 2. Forged server signature must be rejected
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let srv2 = thread::spawn(move || {
        let (mut stream, _) = listener2.accept().unwrap();
        run_mock_scram_exchange(&mut stream, "scram_pw!", true);
    });
    let cfg2 = PgConfig {
        host: addr2.ip().to_string(),
        port: addr2.port(),
        user: "karst_user".to_string(),
        password: "scram_pw!".to_string(),
        database: "karst".to_string(),
        timeout_secs: 5,
        ..PgConfig::default()
    };
    let err = PgConn::connect(&cfg2).unwrap_err();
    assert!(err.contains("signature verification failed"), "{err}");
    srv2.join().unwrap();
}

#[test]
fn postgres_wire_ssl_request_tls_upgrade_and_rejection() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let ca_path = std::env::temp_dir().join(format!("karst_pg_ca_{nanos}.pem"));
    fs::write(&ca_path, PG_TEST_CA_PEM).unwrap();
    let server_cfg = build_server_config_from_pem(PG_TEST_CERT_PEM, PG_TEST_KEY_PEM).unwrap();

    // 1. SSLRequest -> 'S' -> TLS upgrade -> SCRAM-SHA-256
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let scfg = Arc::clone(&server_cfg);
    let srv = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut ssl_pkt = [0u8; 8];
        stream.read_exact(&mut ssl_pkt).unwrap();
        assert_eq!(&ssl_pkt[..4], &8i32.to_be_bytes());
        assert_eq!(&ssl_pkt[4..8], &80_877_103i32.to_be_bytes());
        stream.write_all(b"S").unwrap();
        stream.flush().unwrap();

        let mut tls_stream = accept_tls_stream(scfg, stream).unwrap();
        run_mock_scram_exchange(&mut tls_stream, "tls_secret", false);
        let (tag, payload) = read_pg_frontend_msg(&mut tls_stream);
        assert_eq!(tag, b'Q');
        let sql = String::from_utf8_lossy(&payload[..payload.len() - 1]).to_string();
        assert_eq!(sql, "SELECT 1");
        send_pg_rows(&mut tls_stream, &["n"], &[vec![Some("1")]]);
    });

    let cfg = PgConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "karst_user".to_string(),
        password: "tls_secret".to_string(),
        database: "karst".to_string(),
        timeout_secs: 5,
        tls: TlsConfig {
            mode: TlsMode::VerifyFull,
            ca_cert_path: Some(ca_path.to_string_lossy().to_string()),
            ..TlsConfig::default()
        },
    };
    let mut conn = PgConn::connect(&cfg).expect("TLS Postgres connect");
    let res = conn.query("SELECT 1").unwrap();
    assert_eq!(res.rows, vec![vec![Some("1".to_string())]]);
    drop(conn);
    srv.join().unwrap();

    // 2. Server replies 'N': Require fails, Prefer falls back to plaintext
    for (mode, should_ok) in [(TlsMode::Require, false), (TlsMode::Prefer, true)] {
        let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let a2 = l2.local_addr().unwrap();
        let s2 = thread::spawn(move || {
            let (mut stream, _) = l2.accept().unwrap();
            let mut ssl_pkt = [0u8; 8];
            stream.read_exact(&mut ssl_pkt).unwrap();
            stream.write_all(b"N").unwrap();
            stream.flush().unwrap();
            if should_ok {
                let _ = read_pg_startup(&mut stream);
                write_pg_msg(&mut stream, b'R', &0i32.to_be_bytes());
                write_pg_msg(&mut stream, b'Z', b"I");
                stream.flush().unwrap();
            }
        });
        let cfg_n = PgConfig {
            host: a2.ip().to_string(),
            port: a2.port(),
            tls: TlsConfig {
                mode,
                ..TlsConfig::default()
            },
            ..PgConfig::default()
        };
        let res = PgConn::connect(&cfg_n);
        assert_eq!(res.is_ok(), should_ok);
        s2.join().unwrap();
    }

    let _ = fs::remove_file(ca_path);
}
