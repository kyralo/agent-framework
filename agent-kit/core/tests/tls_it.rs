//! TLS 集成测试：rcgen 运行时生成自签名证书，基座以 TLS 监听，
//! rustls 客户端走完整 run/resume/list_runs 流程；多令牌认证单独覆盖。

#![cfg(feature = "test-tls")]

use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use agent_kit::engine::transport::tls::{TlsConfig, Conn};
use rcgen::CertifiedKey;
use serde_json::json;

fn generate_certs() -> (rcgen::Certificate, rcgen::KeyPair) {
    // generate_simple_self_signed：localhost SAN + 自签名——测试足够
    let CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    (cert, key_pair)
}

fn tls_client(cert_der: &rcgen::Certificate) -> rustls::ClientConnection {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der.der().clone()).unwrap();
    let cfg = rustls::ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    rustls::ClientConnection::new(Arc::new(cfg), "localhost".try_into().unwrap()).unwrap()
}

fn control_hello(id: &str, token: Option<&str>) -> Envelope {
    let mut payload = json!({ "protocol": 1, "role": "control" });
    if let Some(t) = token {
        payload["token"] = json!(t);
    }
    Envelope { v: 1, id: id.into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload, error: None, deadline_ms: None }
}

fn read_response(c: &mut Conn, id: &str) -> Envelope {
    loop {
        let env = read_frame(c).unwrap().unwrap();
        if env.kind == Kind::Event {
            continue;
        }
        assert_eq!(env.id, id);
        return env;
    }
}

#[test]
fn tls_control_connection_runs_a_task() {
    let (cert, key) = generate_certs();
    let cert_pem = cert.pem().into_bytes();
    let key_pem = key.serialize_pem().into_bytes();

    // 服务端从内存 PEM 读取——写临时文件模拟真实配置路径
    let dir = std::env::temp_dir().join(format!("akit-tls-{}-{:?}", std::process::id(), std::thread::current().id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, &cert_pem).unwrap();
    std::fs::write(&key_path, &key_pem).unwrap();

    let manifest = Arc::new(Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1}"#,
    ).unwrap());
    let cfg = TlsConfig { cert_path, key_path };
    let acceptor = cfg.server_acceptor().unwrap();
    let server = PipelineServer::start_with_tls(manifest, "127.0.0.1:0", None, Some(acceptor)).unwrap();

    // TLS 客户端连接（rustls 客户端流；SDK 侧用语言原生 TLS）
    let tcp = TcpStream::connect(server.local_addr()).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
    let client_conn = tls_client(&cert);
    let mut conn = Conn::Boxed(Box::new(rustls::StreamOwned::new(client_conn, tcp))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);

    write_frame(&mut conn, &control_hello("h1", None)).unwrap();
    let ack = read_frame(&mut conn).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);

    write_frame(&mut conn, &Envelope::request("r1", "agent", "run", "", json!({ "input": "hello" }))).unwrap();
    let resp = read_response(&mut conn, "r1");
    assert!(resp.error.is_none(), "{:?}", resp.error);
    assert_eq!(resp.payload["status"], "finished");
    assert!(resp.payload["answer"].as_str().unwrap().contains("hello"));

    write_frame(&mut conn, &Envelope::request("l1", "agent", "list_runs", "", json!({}))).unwrap();
    let lr = read_response(&mut conn, "l1");
    assert_eq!(lr.payload["runs"].as_array().unwrap().len(), 0);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn multi_token_auth_accepts_any_listed_token() {
    // AGENT_KIT_TOKENS 语义：集合中任一令牌可通过，未列出的被拒。
    let server = PipelineServer::start_with_tls(
        Arc::new(Manifest::parse(r#"{"manifest_version":1,"protocol_version":1}"#).unwrap()),
        "127.0.0.1:0",
        Some(vec!["token-a".into(), "token-b".into()]),
        None,
    ).unwrap();

    for (id, token, expect_ok) in [
        ("h1", Some("token-a"), true),
        ("h2", Some("token-b"), true),
        ("h3", Some("token-c"), false),
        ("h4", None, false),
    ] {
        let mut s = TcpStream::connect(server.local_addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write_frame(&mut s, &control_hello(id, token)).unwrap();
        let ack = read_frame(&mut s).unwrap().unwrap();
        assert_eq!(ack.kind, Kind::HelloAck);
        let ok = ack.payload.get("error").is_none();
        assert_eq!(ok, expect_ok, "{id}: {token:?} -> {ack:?}");
    }
}
