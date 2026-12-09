//! TLS 集成测试：rcgen 运行时生成自签名证书，基座以 TLS 监听，
//! rustls 客户端走完整 run/resume/list_runs 流程；多令牌认证单独覆盖。

#![cfg(feature = "test-tls")]

use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use agent_kit::engine::transport::tls::{TlsConfig, Conn};
use rcgen::CertifiedKey;
use serde_json::json;

/// `AGENT_KIT_STATE_DIR` 是进程级环境变量：tls_it 的服务端若共用默认目录，
/// 会争抢同一个 sqlite（事件日志）并引入 flake。持锁到测试结束，顺带串行化
/// 这些重集成用例；每个测试用独立临时目录。
static STATE_LOCK: Mutex<()> = Mutex::new(());

struct StateDir {
    _guard: std::sync::MutexGuard<'static, ()>,
    path: std::path::PathBuf,
}

impl StateDir {
    fn new(tag: &str) -> Self {
        let guard = STATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("akit-tls-state-{}-{nanos}-{tag}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        std::env::set_var("AGENT_KIT_STATE_DIR", &path);
        StateDir { _guard: guard, path }
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        std::env::remove_var("AGENT_KIT_STATE_DIR");
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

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
    Envelope { v: 1, id: id.into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload, error: None, deadline_ms: None, seq: None }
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
    let _state = StateDir::new("task");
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
    let _state = StateDir::new("tokens");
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

#[test]
fn tls_plugin_multiplex_overlaps_requests() {
    let _state = StateDir::new("mux");
    let (cert, key) = generate_certs();
    let dir = std::env::temp_dir().join(format!("akit-tls-mux-{}-{:?}", std::process::id(), std::thread::current().id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, cert.pem().into_bytes()).unwrap();
    std::fs::write(&key_path, key.serialize_pem().into_bytes()).unwrap();

    let manifest = Arc::new(Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,"layers":{"capability":{"llm":{"extensions":[{"plugin":"tlsmux","mode":"replace","required":true}]}}}}"#,
    ).unwrap());
    let acceptor = TlsConfig { cert_path, key_path }.server_acceptor().unwrap();
    let server = PipelineServer::start_with_tls(manifest, "127.0.0.1:0", None, Some(acceptor)).unwrap();

    let tcp = TcpStream::connect(server.local_addr()).unwrap();
    // 串行回归时第二次 read 会在 5s 内失败；成功路径不等超时。
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut conn = Conn::Boxed(Box::new(rustls::StreamOwned::new(tls_client(&cert), tcp))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);
    let hello = json!({ "protocol": 1, "role": "plugin", "plugin": "tlsmux", "version": "0.1.0",
        "capabilities": { "multiplex": true }, "max_in_flight": 4,
        "implements": [ { "slot": "llm", "mode": "replace" } ] });
    write_frame(&mut conn, &Envelope { v: 1, id: "h1".into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload: hello, error: None, deadline_ms: None, seq: None }).unwrap();
    let ack = read_frame(&mut conn).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);
    server.wait_for(&["tlsmux".to_string()], Duration::from_secs(2));
    let plugin = server.plugin("tlsmux").expect("TLS multiplex plugin registered");

    // 两个调用并发进入；服务端 multiplex 时两个 request 都会在任一响应前写出。
    let p1 = plugin.clone();
    let h1 = thread::spawn(move || p1.call_timeout("llm", "complete", "t1", json!({"messages": [{"role":"user","content":"a"}], "tools": []}), Duration::from_secs(10)).unwrap());
    let p2 = plugin.clone();
    let h2 = thread::spawn(move || p2.call_timeout("llm", "complete", "t2", json!({"messages": [{"role":"user","content":"b"}], "tools": []}), Duration::from_secs(10)).unwrap());

    // 插件侧单线程读：先读到两个 request 再应答。串行模式下第二个请求要等第一个
    // 响应后才会写，第二次 read 必然超时——用协议时序而不是墙钟证明多路复用。
    let first = read_frame(&mut conn).expect("first request").expect("first request");
    assert_eq!(first.kind, Kind::Request);
    let second = read_frame(&mut conn)
        .expect("second request must be written before the first response (serial mode times out here)")
        .expect("second request");
    assert_eq!(second.kind, Kind::Request);
    assert_ne!(first.id, second.id);

    for req in [first, second] {
        let payload = json!({ "message": { "role": "assistant", "content": "ok" } });
        write_frame(&mut conn, &Envelope::response(&req.id, payload)).unwrap();
    }
    assert_eq!(h1.join().unwrap()["message"]["content"], "ok");
    assert_eq!(h2.join().unwrap()["message"]["content"], "ok");
    std::fs::remove_dir_all(&dir).ok();
}

/// TLS 控制连接也走 split I/O：同一连接上两个 run 必须并发执行。
/// 判定同样基于协议时序：两个 run 的 llm 请求都必须在任一响应前到达插件；
/// 串行控制面会卡在第二次 read（超时失败）。
#[test]
fn tls_control_connection_runs_requests_concurrently() {
    let _state = StateDir::new("control");
    let (cert, key) = generate_certs();
    let dir = std::env::temp_dir().join(format!("akit-tls-ctrl-{}-{:?}", std::process::id(), std::thread::current().id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, cert.pem().into_bytes()).unwrap();
    std::fs::write(&key_path, key.serialize_pem().into_bytes()).unwrap();

    let manifest = Arc::new(Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,"layers":{"capability":{"llm":{"extensions":[{"plugin":"tlsrun","mode":"replace","required":true}]}}}}"#,
    ).unwrap());
    let acceptor = TlsConfig { cert_path, key_path }.server_acceptor().unwrap();
    let server = PipelineServer::start_with_tls(manifest, "127.0.0.1:0", None, Some(acceptor)).unwrap();

    let tcp = TcpStream::connect(server.local_addr()).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut plugin_conn = Conn::Boxed(Box::new(rustls::StreamOwned::new(tls_client(&cert), tcp))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);
    let hello = json!({ "protocol": 1, "role": "plugin", "plugin": "tlsrun", "version": "0.1.0",
        "capabilities": { "multiplex": true }, "max_in_flight": 2,
        "implements": [ { "slot": "llm", "mode": "replace" } ] });
    write_frame(&mut plugin_conn, &Envelope { v: 1, id: "h1".into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload: hello, error: None, deadline_ms: None, seq: None }).unwrap();
    let ack = read_frame(&mut plugin_conn).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);
    server.wait_for(&["tlsrun".to_string()], Duration::from_secs(2));
    assert!(server.plugin("tlsrun").is_some(), "TLS 插件必须注册成功");

    // 控制连接（同一个 TLS 监听）：连发两个 run。
    let raw = TcpStream::connect(server.local_addr()).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut c = Conn::Boxed(Box::new(rustls::StreamOwned::new(tls_client(&cert), raw))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);
    write_frame(&mut c, &control_hello("h2", None)).unwrap();
    let cack = read_frame(&mut c).unwrap().unwrap();
    assert_eq!(cack.kind, Kind::HelloAck);
    assert!(cack.payload.get("error").is_none(), "{:?}", cack.payload);

    write_frame(&mut c, &Envelope::request("r1", "agent", "run", "", json!({ "input": "a" }))).unwrap();
    write_frame(&mut c, &Envelope::request("r2", "agent", "run", "", json!({ "input": "b" }))).unwrap();

    let first = read_frame(&mut plugin_conn).expect("first llm request").expect("first llm request");
    assert_eq!(first.kind, Kind::Request);
    let second = read_frame(&mut plugin_conn)
        .expect("second run must reach the plugin before the first response (serial control times out here)")
        .expect("second llm request");
    assert_eq!(second.kind, Kind::Request);
    assert_ne!(first.id, second.id);

    for req in [first, second] {
        let payload = json!({ "message": { "role": "assistant", "content": "ok" } });
        write_frame(&mut plugin_conn, &Envelope::response(&req.id, payload)).unwrap();
    }

    let mut done = 0;
    while done < 2 {
        let env = read_frame(&mut c).unwrap().unwrap();
        if env.kind == Kind::Event {
            continue;
        }
        assert_eq!(env.kind, Kind::Response, "{env:?}");
        assert!(env.error.is_none(), "{:?}", env.error);
        assert_eq!(env.payload["status"], "finished");
        assert_eq!(env.payload["answer"], "ok");
        done += 1;
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn tls_plugin_connection_runs_tasks_serially() {
    // R17：TLS 插件连接（读线程不可克隆）→ 串行模式——同一连接多次调用、
    // required 插件经 TLS 接入后 run 端到端可用（此前直接拒绝连接）。
    let _state = StateDir::new("serial");
    let (cert, key) = generate_certs();
    let dir = std::env::temp_dir().join(format!("akit-tls-plugin-{}-{:?}", std::process::id(), std::thread::current().id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, cert.pem().into_bytes()).unwrap();
    std::fs::write(&key_path, key.serialize_pem().into_bytes()).unwrap();

    let manifest = Arc::new(Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,"layers":{"capability":{"llm":{"extensions":[{"plugin":"tlsplug","mode":"replace","required":true}]}}}}"#,
    ).unwrap());
    let cfg = TlsConfig { cert_path, key_path };
    let acceptor = cfg.server_acceptor().unwrap();
    let server = PipelineServer::start_with_tls(manifest, "127.0.0.1:0", None, Some(acceptor)).unwrap();

    // TLS 插件客户端（rustls）：握手 llm replace
    let tcp = TcpStream::connect(server.local_addr()).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let client_conn = tls_client(&cert);
    let mut conn = Conn::Boxed(Box::new(rustls::StreamOwned::new(client_conn, tcp))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);
    let mut hello_payload = json!({ "protocol": 1, "role": "plugin", "plugin": "tlsplug", "version": "0.1.0" });
    hello_payload["implements"] = json!([{ "slot": "llm", "mode": "replace" }]);
    write_frame(&mut conn, &Envelope { v: 1, id: "h1".into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload: hello_payload, error: None, deadline_ms: None, seq: None }).unwrap();
    let ack = read_frame(&mut conn).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);

    // 等服务端注册（握手处理在 accept 线程）
    for _ in 0..100 {
        if server.plugin("tlsplug").is_some() { break; }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(server.plugin("tlsplug").is_some(), "TLS 插件必须注册成功");

    // 插件响应线程：串行复用同一 TLS 连接应答多次 llm 调用
    thread::spawn(move || loop {
        match read_frame(&mut conn) {
            Ok(Some(env)) if env.kind == Kind::Request => {
                let last = env.payload["messages"].as_array().unwrap().iter().rev()
                    .find(|m| m["role"] == "user" || m["role"] == "tool")
                    .map(|m| m["content"].as_str().unwrap_or("")).unwrap_or("");
                let payload = json!({ "message": { "role": "assistant", "content": format!("tls-echo: {last}") } });
                let _ = write_frame(&mut conn, &Envelope::response(&env.id, payload));
            }
            _ => break,
        }
    });

    // 控制连接（同样走 TLS——TLS 监听下所有连接统一升级）：连续两次 run，
    // 都经同一条 TLS 插件连接完成
    let raw = TcpStream::connect(server.local_addr()).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut c = Conn::Boxed(Box::new(rustls::StreamOwned::new(tls_client(&cert), raw))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);
    write_frame(&mut c, &control_hello("h2", None)).unwrap();
    let cack = read_frame(&mut c).unwrap().unwrap();
    assert_eq!(cack.kind, Kind::HelloAck);
    assert!(cack.payload.get("error").is_none(), "{:?}", cack.payload);
    write_frame(&mut c, &Envelope::request("r1", "agent", "run", "", json!({ "input": "hello" }))).unwrap();
    let resp = read_response(&mut c, "r1");
    assert!(resp.error.is_none(), "{:?}", resp.error);
    assert_eq!(resp.payload["answer"], "tls-echo: hello");
    assert_eq!(resp.payload["status"], "finished");

    write_frame(&mut c, &Envelope::request("r2", "agent", "run", "", json!({ "input": "again" }))).unwrap();
    let resp2 = read_response(&mut c, "r2");
    assert_eq!(resp2.payload["answer"], "tls-echo: again", "第二次串行调用必须复用同一 TLS 连接");

    std::fs::remove_dir_all(&dir).ok();
}
