//! TLS 集成测试：rcgen 运行时生成自签名证书，基座以 TLS 监听，
//! rustls 客户端走完整 run/resume/list_runs 流程；多令牌认证单独覆盖。

#![cfg(feature = "test-tls")]

use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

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

#[test]
fn tls_plugin_multiplex_overlaps_requests() {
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
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let conn = Conn::Boxed(Box::new(rustls::StreamOwned::new(tls_client(&cert), tcp))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);
    let shared = Arc::new(Mutex::new(conn));
    {
        let mut g = shared.lock().unwrap();
        let hello = json!({ "protocol": 1, "role": "plugin", "plugin": "tlsmux", "version": "0.1.0",
            "capabilities": { "multiplex": true }, "max_in_flight": 4,
            "implements": [ { "slot": "llm", "mode": "replace" } ] });
        write_frame(&mut *g, &Envelope { v: 1, id: "h1".into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload: hello, error: None, deadline_ms: None }).unwrap();
        let ack = read_frame(&mut *g).unwrap().unwrap();
        assert_eq!(ack.kind, Kind::HelloAck);
        assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);
    }
    for _ in 0..100 {
        if server.plugin("tlsmux").is_some() { break; }
        thread::sleep(Duration::from_millis(20));
    }
    let plugin = server.plugin("tlsmux").expect("TLS multiplex plugin registered");

    // 插件侧：同一 TLS 连接上读请求、按请求起线程延迟响应（写端加锁）。
    // 在途计数与历史峰值必须分开：同一个原子先 add 再 fetch_max(now) 等于没记峰值。
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let in_flight2 = in_flight.clone();
    let peak2 = peak.clone();
    let reader = shared.clone();
    let responder = shared.clone();
    thread::spawn(move || {
        // 只读本轮两个请求：读循环退出后响应线程才能拿到同一 TLS 连接的写锁
        // （客户端 rustls 流不可拆分；这里刻意只验证服务端 TLS split driver）。
        let mut handled = 0;
        while handled < 2 {
            let env = {
                let mut g = reader.lock().unwrap();
                match read_frame(&mut *g) {
                    Ok(Some(e)) => e,
                    _ => break,
                }
            };
            if env.kind != Kind::Request { continue; }
            handled += 1;
            let writer = responder.clone();
            let in_flight = in_flight2.clone();
            let peak = peak2.clone();
            thread::spawn(move || {
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(300));
                in_flight.fetch_sub(1, Ordering::SeqCst);
                let payload = json!({ "message": { "role": "assistant", "content": "ok" } });
                let mut g = writer.lock().unwrap();
                let _ = write_frame(&mut *g, &Envelope::response(&env.id, payload));
            });
        }
    });

    let started = Instant::now();
    let p1 = plugin.clone();
    let h1 = thread::spawn(move || p1.call_timeout("llm", "complete", "t1", json!({"messages": [{"role":"user","content":"a"}], "tools": []}), Duration::from_secs(5)).unwrap());
    let p2 = plugin.clone();
    let h2 = thread::spawn(move || p2.call_timeout("llm", "complete", "t2", json!({"messages": [{"role":"user","content":"b"}], "tools": []}), Duration::from_secs(5)).unwrap());
    h1.join().unwrap();
    h2.join().unwrap();
    assert!(peak.load(Ordering::SeqCst) >= 2, "TLS 插件连接应有两个在途请求");
    assert!(started.elapsed() < Duration::from_millis(550), "TLS 多路复用未重叠: {:?}", started.elapsed());
    std::fs::remove_dir_all(&dir).ok();
}

/// TLS 控制连接也走 split I/O：同一连接上两个 run 必须并发执行，
/// 而不是旧实现的"控制循环内同步执行"。
#[test]
fn tls_control_connection_runs_requests_concurrently() {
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

    // 插件：TLS 连接，每个 llm 请求延迟 300ms；两个 run 并发时总耗时 ≈300ms。
    let tcp = TcpStream::connect(server.local_addr()).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let plugin_conn = Conn::Boxed(Box::new(rustls::StreamOwned::new(tls_client(&cert), tcp))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);
    let plugin_shared = Arc::new(Mutex::new(plugin_conn));
    {
        let mut g = plugin_shared.lock().unwrap();
        let hello = json!({ "protocol": 1, "role": "plugin", "plugin": "tlsrun", "version": "0.1.0",
            "capabilities": { "multiplex": true }, "max_in_flight": 4,
            "implements": [ { "slot": "llm", "mode": "replace" } ] });
        write_frame(&mut *g, &Envelope { v: 1, id: "h1".into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload: hello, error: None, deadline_ms: None }).unwrap();
        let ack = read_frame(&mut *g).unwrap().unwrap();
        assert_eq!(ack.kind, Kind::HelloAck);
        assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);
    }
    server.wait_for(&["tlsrun".to_string()], Duration::from_secs(2));
    assert!(server.plugin("tlsrun").is_some(), "TLS 插件必须注册成功");

    let reader = plugin_shared.clone();
    let responder = plugin_shared.clone();
    thread::spawn(move || {
        let mut handled = 0;
        while handled < 2 {
            let env = {
                let mut g = reader.lock().unwrap();
                match read_frame(&mut *g) {
                    Ok(Some(e)) => e,
                    _ => break,
                }
            };
            if env.kind != Kind::Request {
                continue;
            }
            handled += 1;
            let writer = responder.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                let payload = json!({ "message": { "role": "assistant", "content": "ok" } });
                let mut g = writer.lock().unwrap();
                let _ = write_frame(&mut *g, &Envelope::response(&env.id, payload));
            });
        }
    });

    // 控制连接（同一个 TLS 监听）：连发两个 run，再收两个响应。
    let raw = TcpStream::connect(server.local_addr()).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut c = Conn::Boxed(Box::new(rustls::StreamOwned::new(tls_client(&cert), raw))
        as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>);
    write_frame(&mut c, &control_hello("h2", None)).unwrap();
    let cack = read_frame(&mut c).unwrap().unwrap();
    assert_eq!(cack.kind, Kind::HelloAck);
    assert!(cack.payload.get("error").is_none(), "{:?}", cack.payload);

    let started = Instant::now();
    write_frame(&mut c, &Envelope::request("r1", "agent", "run", "", json!({ "input": "a" }))).unwrap();
    write_frame(&mut c, &Envelope::request("r2", "agent", "run", "", json!({ "input": "b" }))).unwrap();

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
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_millis(550), "TLS 控制面未并发执行两个 run: {elapsed:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn tls_plugin_connection_runs_tasks_serially() {
    // R17：TLS 插件连接（读线程不可克隆）→ 串行模式——同一连接多次调用、
    // required 插件经 TLS 接入后 run 端到端可用（此前直接拒绝连接）。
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
    write_frame(&mut conn, &Envelope { v: 1, id: "h1".into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload: hello_payload, error: None, deadline_ms: None }).unwrap();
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
