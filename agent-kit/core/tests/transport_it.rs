//! 传输层超时语义回归：握手读超时只保护 hello 帧，握手完成后必须清除。
//!
//! 历史缺陷：SO_RCVTIMEO 曾全局常驻（10s）——超过它的慢 LLM 响应被误判"插件断开"，
//! 空闲插件连接被关闭，空闲控制连接会连带触发基座退出。这里用可注入的小握手超时
//! 把复现窗口从 10s 压到几百毫秒，三条路径各一条回归。

use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use serde_json::{json, Value};

const HANDSHAKE: Duration = Duration::from_millis(400);
/// 3 倍握手超时：旧实现下这个空闲时长必然触发 SO_RCVTIMEO。
const PAST_TIMEOUT: Duration = Duration::from_millis(1200);

const MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "pipeline": { "connect_timeout_ms": 2000 },
  "layers": { "capability": {
    "llm": { "extensions": [ { "plugin": "fake", "mode": "replace", "required": true } ] }
  } }
}"#;

fn env(kind: Kind, id: &str, payload: Value) -> Envelope {
    Envelope { v: 1, id: id.into(), kind, slot: String::new(), method: String::new(), trace_id: String::new(), payload, error: None, deadline_ms: None, seq: None }
}

fn hello(addr: SocketAddr, payload: Value) -> (TcpStream, Envelope) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    write_frame(&mut s, &env(Kind::Hello, "h", payload)).unwrap();
    let ack = read_frame(&mut s).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    (s, ack)
}

fn start_server() -> PipelineServer {
    let m = Arc::new(Manifest::parse(MANIFEST).unwrap());
    PipelineServer::start_with_tls_handshake_timeout(m, "127.0.0.1:0", None, None, HANDSHAKE).unwrap()
}

fn read_response(c: &mut TcpStream, id: &str) -> Envelope {
    loop {
        let env = read_frame(c).unwrap().unwrap();
        if env.kind == Kind::Event {
            continue;
        }
        assert_eq!(env.kind, Kind::Response);
        assert_eq!(env.id, id);
        return env;
    }
}

/// 慢插件：握手立刻完成，但对 llm 请求延迟 PAST_TIMEOUT 才响应。
/// 旧实现下读线程在延迟窗口内撞上 SO_RCVTIMEO → 连接被判断开 → run 失败。
#[test]
fn slow_plugin_response_survives_past_handshake_timeout() {
    let server = start_server();
    let (mut s, ack) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "plugin": "fake", "implements": [ { "slot": "llm", "mode": "replace" } ] }),
    );
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 1);
    thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut s) {
            // 模拟慢模型：超过握手超时后才回——握手超时必须已被清除
            thread::sleep(PAST_TIMEOUT);
            let payload = json!({ "message": { "role": "assistant", "content": "slow but alive" } });
            write_frame(&mut s, &env(Kind::Response, &req.id, payload)).unwrap();
        }
    });

    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));
    write_frame(&mut c, &Envelope::request("r1", "agent", "run", "", json!({ "input": "hello" }))).unwrap();
    let resp = read_response(&mut c, "r1");
    assert!(resp.error.is_none(), "{:?}", resp.error);
    assert_eq!(resp.payload["status"], "finished");
    assert_eq!(resp.payload["answer"], "slow but alive");
}

/// 只连不发话的客户端：握手读超时仍然生效——连接在超时后由基座关闭。
#[test]
fn silent_client_is_disconnected_after_handshake_timeout() {
    let server = start_server();
    let mut s = TcpStream::connect(server.local_addr()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let started = Instant::now();
    // 基座关闭连接 → 客户端读到干净的 EOF（Ok(None)）；若基座不关（缺陷回归），
    // 读会先撞客户端自己的 5s 超时（Err）。
    let eof = read_frame(&mut s);
    assert!(started.elapsed() < Duration::from_secs(4), "应在握手超时后很快关闭，实际 {:?}", started.elapsed());
    assert!(matches!(eof, Ok(None)), "应为干净 EOF，实际 {eof:?}");
}

/// 空闲控制连接：静默超过握手超时后再发请求必须仍可用。
/// 旧实现下 request_loop 读超时 → serve_control 报错 → 基座整体退出。
#[test]
fn idle_control_connection_survives_and_serves() {
    let server = start_server();
    // 清单要求 required 插件：先让假插件完成握手（之后它保持空闲即可——status 不经 llm）
    let (_ps, ack) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "plugin": "fake", "implements": [ { "slot": "llm", "mode": "replace" } ] }),
    );
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 1);

    let (mut c, cack) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));
    assert!(cack.payload.get("error").is_none(), "{:?}", cack.payload);

    thread::sleep(PAST_TIMEOUT);
    write_frame(&mut c, &Envelope::request("s1", "agent", "status", "", json!({}))).unwrap();
    let resp = read_response(&mut c, "s1");
    assert!(resp.error.is_none(), "{:?}", resp.error);
    assert_eq!(resp.payload["status"], "ready");

    // 同一条连接继续可用
    write_frame(&mut c, &Envelope::request("s2", "agent", "status", "", json!({}))).unwrap();
    let resp2 = read_response(&mut c, "s2");
    assert!(resp2.error.is_none());
}

// ---- 心跳（ping/pong）----
const HEARTBEAT: Duration = Duration::from_millis(200);

fn start_heartbeat_server() -> PipelineServer {
    let m = Arc::new(Manifest::parse(MANIFEST).unwrap());
    PipelineServer::start_with_heartbeat(m, "127.0.0.1:0", None, None, HEARTBEAT).unwrap()
}

fn heartbeat_hello(server: &PipelineServer) -> TcpStream {
    let (s, ack) = hello(
        server.local_addr(),
        json!({
            "protocol": 1, "plugin": "fake", "version": "0.1.0",
            "capabilities": { "heartbeat": true, "multiplex": true },
            "max_in_flight": 2,
            "implements": [ { "slot": "llm", "mode": "replace" } ]
        }),
    );
    assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    s
}

/// 声明 heartbeat 且正常回 pong 的空闲插件：收到多次 ping、连接保持可用。
#[test]
fn heartbeat_pong_keeps_idle_plugin_alive() {
    let server = start_heartbeat_server();
    let mut s = heartbeat_hello(&server);
    let plugin = server.plugin("fake").expect("plugin registered");
    let pongs = Arc::new(AtomicUsize::new(0));
    let pongs2 = pongs.clone();
    thread::spawn(move || loop {
        match read_frame(&mut s) {
            Ok(Some(req)) if req.kind == Kind::Ping => {
                pongs2.fetch_add(1, Ordering::SeqCst);
                write_frame(&mut s, &Envelope::pong(&req.id)).unwrap();
            }
            Ok(Some(req)) if req.kind == Kind::Request => {
                let payload = json!({ "message": { "role": "assistant", "content": "hb-ok" } });
                write_frame(&mut s, &env(Kind::Response, &req.id, payload)).unwrap();
            }
            _ => break,
        }
    });

    // 空闲 > 3 个心跳周期：连接不能被误杀，且必须真的收到 ping。
    thread::sleep(HEARTBEAT.saturating_mul(4));
    assert!(!plugin.is_closed(), "正常回 pong 的连接不应被心跳断开");
    let got = pongs.load(Ordering::SeqCst);
    assert!(got >= 3, "应收到至少 3 次 ping，实际 {got}");

    // 心跳之后普通调用仍然可用（半开检测不影响业务）。
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));
    write_frame(&mut c, &Envelope::request("r1", "agent", "run", "", json!({ "input": "hello" }))).unwrap();
    let resp = read_response(&mut c, "r1");
    assert!(resp.error.is_none(), "{:?}", resp.error);
    assert_eq!(resp.payload["answer"], "hb-ok");
}

/// 声明 heartbeat 但从不回 pong 的插件：两个周期无入站帧后由基座断开。
#[test]
fn heartbeat_timeout_disconnects_silent_plugin() {
    let server = start_heartbeat_server();
    let _s = heartbeat_hello(&server);
    let plugin = server.plugin("fake").expect("plugin registered");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !plugin.is_closed() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(plugin.is_closed(), "不回 pong 的插件应在心跳超时后被断开");
}

// ---- 断线重连 ----

fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    cond()
}

/// 插件断线后以同名重新握手：槽位持有的稳定句柄自动切到新连接，
/// 不需要重新装配（对照旧实现：槽位拿着已关闭的 Arc，重连也救不回来）。
#[test]
fn plugin_reconnect_rebinds_stable_handle() {
    let server = start_server();
    let plugin_hello = json!({
        "protocol": 1, "plugin": "fake", "version": "0.1.0",
        "capabilities": { "multiplex": true },
        "max_in_flight": 2,
        "implements": [ { "slot": "llm", "mode": "replace" } ]
    });
    let (s1, ack) = hello(server.local_addr(), plugin_hello.clone());
    assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let handle = server.plugin("fake").expect("plugin registered");

    // 第一代连接断开 → 句柄进入断开态。
    drop(s1);
    assert!(wait_until(|| handle.is_closed()), "旧连接应被判定断开");

    // 同名重连：注册表不再新增第二个 PluginConn，而是原地 rebind。
    let (mut s2, ack2) = hello(server.local_addr(), plugin_hello);
    assert!(ack2.payload.get("error").is_none(), "{:?}", ack2.payload);
    assert!(wait_until(|| !handle.is_closed()), "重连后句柄应恢复可用");
    assert!(Arc::ptr_eq(&handle, &server.plugin("fake").unwrap()), "重连必须复用同一稳定句柄");

    thread::spawn(move || loop {
        match read_frame(&mut s2) {
            Ok(Some(req)) if req.kind == Kind::Request => {
                let payload = json!({ "message": { "role": "assistant", "content": "reconnected" } });
                write_frame(&mut s2, &env(Kind::Response, &req.id, payload)).unwrap();
            }
            _ => break,
        }
    });

    let out = handle
        .call_timeout(
            "llm",
            "complete",
            "t-reconnect",
            json!({ "messages": [ { "role": "user", "content": "x" } ], "tools": [] }),
            Duration::from_secs(2),
        )
        .expect("重连后的调用必须成功");
    assert_eq!(out["message"]["content"], "reconnected");
}
