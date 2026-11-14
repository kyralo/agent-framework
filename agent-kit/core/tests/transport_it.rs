//! 传输层超时语义回归：握手读超时只保护 hello 帧，握手完成后必须清除。
//!
//! 历史缺陷：SO_RCVTIMEO 曾全局常驻（10s）——超过它的慢 LLM 响应被误判"插件断开"，
//! 空闲插件连接被关闭，空闲控制连接会连带触发基座退出。这里用可注入的小握手超时
//! 把复现窗口从 10s 压到几百毫秒，三条路径各一条回归。

use std::net::{SocketAddr, TcpStream};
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
    Envelope { v: 1, id: id.into(), kind, slot: String::new(), method: String::new(), trace_id: String::new(), payload, error: None, deadline_ms: None }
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
