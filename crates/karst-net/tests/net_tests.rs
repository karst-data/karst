use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_net::crypto::{
    base64_decode, base64_encode, constant_time_eq, hmac_sha256, pbkdf2_hmac_sha256,
    random_nonce_base64, sha256,
};
use karst_net::tls::{accept_tls_stream, build_server_config_from_pem};
use karst_net::{StreamTransport, TlsConfig, TlsMode};

const TEST_CA_CERT_PEM: &str = "\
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

const TEST_CERT_PEM: &str = "\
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

const TEST_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg+DIKg1SaoUkmeLoG
QjCeC2pt0j0mK2iFnUTX24JImCOhRANCAARK4WwcUv86ZpML9bUPrzwahQXhV1HO
6vHeSdDXVEb8kEUnhVkahS8PiyJs/uQ6HYPjV0R2YxUMNHc9j4I9cVEL
-----END PRIVATE KEY-----
";

fn temp_ca_file(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let path = std::env::temp_dir().join(format!("karst_net_{name}_{nanos}.pem"));
    fs::write(&path, TEST_CA_CERT_PEM).expect("write temp CA cert");
    path
}

#[test]
fn hmac_sha256_rfc4231_vector_1() {
    let key = [0x0bu8; 20];
    let data = b"Hi There";
    let mac = hmac_sha256(&key, data);
    let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
}

#[test]
fn scram_sha256_rfc7677_proof_vector() {
    // RFC 7677 Section 3 test vector (`password = "pencil"`, salt = b64("W22ZaJ0SNY7soEsUEjb6gQ=="), i = 4096)
    let salt = base64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").expect("valid b64 salt");
    let salted = pbkdf2_hmac_sha256(b"pencil", &salt, 4096);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = sha256(&client_key);
    let auth_message = "n=user,r=rOprNGfwEbeRWgbNEkqO,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
    let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());
    let mut proof = [0u8; 32];
    for i in 0..32 {
        proof[i] = client_key[i] ^ client_sig[i];
    }
    assert_eq!(
        base64_encode(&proof),
        "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
    );
    let server_key = hmac_sha256(&salted, b"Server Key");
    let server_sig = hmac_sha256(&server_key, auth_message.as_bytes());
    assert_eq!(
        base64_encode(&server_sig),
        "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
    );
}

#[test]
fn base64_and_constant_time_helpers() {
    let raw = b"karst-scram-sha256";
    let enc = base64_encode(raw);
    assert_eq!(base64_decode(&enc).expect("decode"), raw);
    assert!(constant_time_eq(b"abc", b"abc"));
    assert!(!constant_time_eq(b"abc", b"abd"));
    assert!(!constant_time_eq(b"abc", b"abcd"));
    let nonce = random_nonce_base64(18);
    assert!(nonce.len() >= 24);
}

#[test]
fn tls_mode_parse_variants() {
    assert_eq!(TlsMode::parse("disable").unwrap(), TlsMode::Disable);
    assert_eq!(TlsMode::parse("prefer").unwrap(), TlsMode::Prefer);
    assert_eq!(TlsMode::parse("require").unwrap(), TlsMode::Require);
    assert_eq!(TlsMode::parse("verify-ca").unwrap(), TlsMode::VerifyCa);
    assert_eq!(TlsMode::parse("verify-full").unwrap(), TlsMode::VerifyFull);
    assert!(TlsMode::parse("bogus").is_err());
}

fn spawn_echo_tls_server() -> (u16, thread::JoinHandle<()>) {
    let server_cfg = build_server_config_from_pem(TEST_CERT_PEM, TEST_KEY_PEM).expect("server cfg");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            if let Ok(mut tls) = accept_tls_stream(Arc::clone(&server_cfg), stream) {
                let mut buf = [0u8; 4];
                if tls.read_exact(&mut buf).is_ok() {
                    let _ = tls.write_all(&buf);
                    let _ = tls.flush();
                }
            }
        }
    });
    (port, handle)
}

#[test]
fn tls_verify_full_require_and_rejection_work_over_loopback() {
    let ca_path = temp_ca_file("verify_full");

    // 1. VerifyFull with matching test CA succeeds.
    let (port, h1) = spawn_echo_tls_server();
    let tcp = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let cfg = TlsConfig {
        mode: TlsMode::VerifyFull,
        ca_cert_path: Some(ca_path.to_string_lossy().to_string()),
        ..TlsConfig::default()
    };
    let mut tr = StreamTransport::upgrade_tls(tcp, "127.0.0.1", &cfg).expect("tls upgrade");
    assert!(tr.is_tls());
    tr.write_all(b"ping").unwrap();
    tr.flush().unwrap();
    let mut out = [0u8; 4];
    tr.read_exact(&mut out).unwrap();
    assert_eq!(&out, b"ping");
    let _ = h1.join();

    // 2. Require without CA succeeds (skips CA validation, encrypts link).
    let (port, h2) = spawn_echo_tls_server();
    let tcp = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let cfg_req = TlsConfig {
        mode: TlsMode::Require,
        ..TlsConfig::default()
    };
    let mut tr2 = StreamTransport::upgrade_tls(tcp, "127.0.0.1", &cfg_req).expect("require tls");
    tr2.write_all(b"pong").unwrap();
    tr2.flush().unwrap();
    let mut out2 = [0u8; 4];
    tr2.read_exact(&mut out2).unwrap();
    assert_eq!(&out2, b"pong");
    let _ = h2.join();

    // 3. VerifyFull without custom CA rejects self-signed cert.
    let (port, h3) = spawn_echo_tls_server();
    let tcp = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let cfg_fail = TlsConfig {
        mode: TlsMode::VerifyFull,
        ..TlsConfig::default()
    };
    assert!(StreamTransport::upgrade_tls(tcp, "127.0.0.1", &cfg_fail).is_err());
    let _ = h3.join();

    // 4. VerifyCa with custom CA accepts mismatched hostname.
    let (port, h4) = spawn_echo_tls_server();
    let tcp = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let cfg_ca = TlsConfig {
        mode: TlsMode::VerifyCa,
        ca_cert_path: Some(ca_path.to_string_lossy().to_string()),
        ..TlsConfig::default()
    };
    let mut tr4 =
        StreamTransport::upgrade_tls(tcp, "wrong-host.example", &cfg_ca).expect("verify-ca");
    tr4.write_all(b"caok").unwrap();
    tr4.flush().unwrap();
    let mut out4 = [0u8; 4];
    tr4.read_exact(&mut out4).unwrap();
    assert_eq!(&out4, b"caok");
    let _ = h4.join();

    let _ = fs::remove_file(ca_path);
}
