//! 入口（控制连接）场景：入口拉起基座后，经控制连接下发任务；插件提供模型层。
//! 这里用纯 Rust 的假入口与假插件，不依赖 Java。

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use serde_json::{json, Value};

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
    write_frame(&mut s, &env(Kind::Hello, "h", payload)).unwrap();
    let ack = read_frame(&mut s).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    (s, ack)
}

/// 假插件：替换模型层，回 "fake: <最后一条消息>"。
fn start_fake_plugin(addr: SocketAddr, token: &str) {
    let (mut s, ack) = hello(
        addr,
        json!({ "protocol": 1, "plugin": "fake", "token": token, "implements": [ { "slot": "llm", "mode": "replace" } ] }),
    );
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 1);
    thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut s) {
            let msgs = req.payload["messages"].as_array().unwrap();
            let last = msgs.iter().rev().find(|m| m["role"] == "user" || m["role"] == "tool")
                .map(|m| m["content"].as_str().unwrap_or("")).unwrap_or("");
            let payload = json!({ "message": { "role": "assistant", "content": format!("fake: {last}") } });
            write_frame(&mut s, &env(Kind::Response, &req.id, payload)).unwrap();
        }
    });
}

fn start_server(token: Option<&str>) -> PipelineServer {
    let m = Arc::new(Manifest::parse(MANIFEST).unwrap());
    PipelineServer::start_with(m, "127.0.0.1:0", token.map(String::from)).unwrap()
}

fn request(id: &str, method: &str, payload: Value) -> Envelope {
    Envelope::request(id, "agent", method, "", payload)
}

/// 读到指定 id 的响应为止；实时推送的 event 帧跳过（并可断言它们先于响应到达）。
fn read_response(c: &mut TcpStream, id: &str) -> (Envelope, usize) {
    let mut events = 0;
    loop {
        let env = read_frame(c).unwrap().unwrap();
        if env.kind == Kind::Event {
            assert!(env.seq.is_some(), "控制连接的事件帧必须带总线序号（断线重放去重）");
            events += 1;
            continue;
        }
        assert_eq!(env.kind, Kind::Response);
        assert_eq!(env.id, id, "响应必须按请求 id 匹配");
        return (env, events);
    }
}

#[test]
fn control_run_returns_answer_and_events() {
    let server = start_server(Some("secret"));
    start_fake_plugin(server.local_addr(), "secret");
    let (mut c, ack) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control", "token": "secret" }));
    assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);

    write_frame(&mut c, &request("r1", "run", json!({ "input": "hello" }))).unwrap();
    let (resp, live_events) = read_response(&mut c, "r1");
    assert!(resp.error.is_none(), "{:?}", resp.error);
    // 实时推送与响应写回分属订阅者转发线程/请求线程，负载下存在竞争窗口——
    // 断言至少 run_started 先于响应到达（>=1），不锁定精确条数。
    assert!(live_events >= 1, "run_started 应在响应之前实时推送，实际收到 {live_events} 条");
    assert_eq!(resp.payload["answer"], "fake: hello");
    assert_eq!(resp.payload["status"], "finished");
    assert_eq!(resp.payload["steps"], 1);
    assert!(resp.payload["run_id"].as_str().unwrap().starts_with("r-"));
    let events = resp.payload["events"].as_array().unwrap();
    assert_eq!(events.first().unwrap()["type"], "run_started");
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    assert_eq!(events.first().unwrap()["run_id"], resp.payload["run_id"]);

    // 同一条控制连接可以连续下发多个任务，事件只含各自这一次。
    write_frame(&mut c, &request("r2", "run", json!({ "input": "again" }))).unwrap();
    let (resp2, _) = read_response(&mut c, "r2");
    assert_eq!(resp2.payload["answer"], "fake: again");
    assert_eq!(resp2.payload["events"].as_array().unwrap().iter().filter(|e| e["type"] == "run_started").count(), 1);
}

#[test]
fn bad_input_and_unknown_method_are_errors_not_crashes() {
    let server = start_server(None);
    start_fake_plugin(server.local_addr(), "");
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));

    write_frame(&mut c, &request("r1", "run", json!({}))).unwrap();
    assert_eq!(read_response(&mut c, "r1").0.error.unwrap().code, "bad_request");

    write_frame(&mut c, &request("r2", "nope", json!({}))).unwrap();
    assert_eq!(read_response(&mut c, "r2").0.error.unwrap().code, "unsupported");

    write_frame(&mut c, &request("r3", "run", json!({ "input": "still alive" }))).unwrap();
    assert_eq!(read_response(&mut c, "r3").0.payload["answer"], "fake: still alive");
}

#[test]
fn wrong_token_is_refused_for_control_and_plugin() {
    let server = start_server(Some("secret"));
    let (_c, ack) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control", "token": "nope" }));
    assert_eq!(ack.payload["error"], "bad token");
    let (_p, ack) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "plugin": "fake", "implements": [ { "slot": "llm", "mode": "replace" } ] }),
    );
    assert_eq!(ack.payload["error"], "bad token");
    assert!(server.plugin("fake").is_none());
}

#[test]
fn shutdown_request_releases_wait_shutdown() {
    let server = start_server(None);
    start_fake_plugin(server.local_addr(), "");
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));
    let waiter = server.clone();
    let t = thread::spawn(move || waiter.wait_shutdown());
    write_frame(&mut c, &request("s", "shutdown", json!({}))).unwrap();
    assert!(read_response(&mut c, "s").0.error.is_none());
    t.join().unwrap();
}

#[test]
fn control_disconnect_shuts_the_base_down() {
    let server = start_server(None);
    start_fake_plugin(server.local_addr(), "");
    let (c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));
    let waiter = server.clone();
    let t = thread::spawn(move || waiter.wait_shutdown());
    drop(c);
    t.join().unwrap();
}

#[test]
fn control_protocol_mismatch_is_refused() {
    let server = start_server(None);
    let (_c, ack) = hello(
        server.local_addr(),
        json!({ "protocol": 99, "role": "control", "session_id": "s-proto" }),
    );
    let err = ack.payload["error"].as_str().unwrap_or("");
    assert!(err.contains("protocol mismatch"), "{:?}", ack.payload);
}

#[test]
fn missing_required_plugin_fails_control_handshake() {
    let server = start_server(None);
    // 不启动插件：清单里它是 required。
    let (_c, ack) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));
    assert!(ack.payload["error"].as_str().unwrap().contains("fake"), "{:?}", ack.payload);
    thread::sleep(Duration::from_millis(50));
}

// ---------------------------------------------------------------- 挂起 / 恢复 / 草稿区（经控制连接）

/// 假插件：模型层 + 一个写工具 `save`。模型先调 `save`，拿到结果后回 "saved: <结果>"。
fn start_writer_plugin(addr: SocketAddr) {
    let (mut s, ack) = hello(
        addr,
        json!({ "protocol": 1, "plugin": "fake", "implements": [
            { "slot": "llm", "mode": "replace" },
            { "slot": "tools", "mode": "add",
              "tools": [ { "name": "save", "parameters": { "type": "object" }, "side_effect": "write" } ] } ] }),
    );
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 2);
    thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = if req.slot == "llm" {
                let msgs = req.payload["messages"].as_array().unwrap();
                let last = msgs.iter().rev().find(|m| m["role"] == "user" || m["role"] == "tool")
                    .cloned().unwrap_or_default();
                let message = if last["role"] == "tool" {
                    json!({ "role": "assistant", "content": format!("saved: {}", last["content"].as_str().unwrap()) })
                } else {
                    json!({ "role": "assistant", "content": "",
                            "tool_calls": [ { "id": "w1", "name": "save", "arguments": {} } ] })
                };
                json!({ "message": message })
            } else {
                json!({ "content": "written", "is_error": false })
            };
            write_frame(&mut s, &env(Kind::Response, &req.id, payload)).unwrap();
        }
    });
}

const WRITER_MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "pipeline": { "connect_timeout_ms": 2000 },
  "layers": { "capability": {
    "llm":   { "extensions": [ { "plugin": "fake", "mode": "replace", "required": true } ] },
    "tools": { "extensions": [ { "plugin": "fake", "mode": "add", "required": true } ] }
  } }
}"#;

#[test]
fn write_tool_suspends_over_the_control_connection_and_resume_finishes_it() {
    let m = Arc::new(Manifest::parse(WRITER_MANIFEST).unwrap());
    let server = PipelineServer::start_with(m, "127.0.0.1:0", None).unwrap();
    start_writer_plugin(server.local_addr());
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));

    write_frame(&mut c, &request("r1", "run", json!({ "input": "please save" }))).unwrap();
    let (r, _) = read_response(&mut c, "r1");
    assert!(r.error.is_none(), "{:?}", r.error);
    assert_eq!(r.payload["status"], "suspended");
    assert!(r.payload["answer"].is_null());
    assert!(r.payload["suspended_reason"].as_str().unwrap().contains("save"));
    let token = r.payload["resume_token"].as_str().unwrap().to_string();
    assert_eq!(r.payload["events"].as_array().unwrap().last().unwrap()["type"], "run_suspended");

    write_frame(&mut c, &request("r2", "resume", json!({ "resume_token": token, "approve": true }))).unwrap();
    let (done, _) = read_response(&mut c, "r2");
    assert!(done.error.is_none(), "{:?}", done.error);
    assert_eq!(done.payload["status"], "finished");
    assert_eq!(done.payload["answer"], "saved: written");
    assert_eq!(done.payload["run_id"], r.payload["run_id"]);

    // 令牌用过即失效。
    write_frame(&mut c, &request("r3", "resume", json!({ "resume_token": token, "approve": true }))).unwrap();
    assert_eq!(read_response(&mut c, "r3").0.error.unwrap().code, "resume_failed");
}

#[test]
fn cancel_while_suspended_is_honored_after_resume() {
    // 挂起期间 agent.cancel 置位的标记必须被 resume 重建的 Budget 继承；
    // 历史缺陷：resume 新建 Budget 未绑定 registry 的 cancel Arc，取消被忽略。
    let m = Arc::new(Manifest::parse(WRITER_MANIFEST).unwrap());
    let server = PipelineServer::start_with(m, "127.0.0.1:0", None).unwrap();
    start_writer_plugin(server.local_addr());
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));

    write_frame(&mut c, &request("r1", "run", json!({ "input": "please save" }))).unwrap();
    let (r, _) = read_response(&mut c, "r1");
    assert_eq!(r.payload["status"], "suspended");
    let run_id = r.payload["run_id"].as_str().unwrap().to_string();
    let token = r.payload["resume_token"].as_str().unwrap().to_string();

    write_frame(&mut c, &request("c1", "cancel", json!({ "run_id": run_id }))).unwrap();
    let (cancelled, _) = read_response(&mut c, "c1");
    assert_eq!(cancelled.payload["cancelled"], true);

    write_frame(&mut c, &request("r2", "resume", json!({ "resume_token": token, "approve": true }))).unwrap();
    let (resumed, _) = read_response(&mut c, "r2");
    let err = resumed.error.expect("恢复后的运行必须观察到挂起期间的取消");
    assert_eq!(err.code, "resume_failed");
    assert!(err.message.contains("run cancelled"), "取消文案应准确: {}", err.message);

    // 取消后不再出现在活跃运行列表。
    write_frame(&mut c, &request("l1", "list_runs", json!({}))).unwrap();
    let (lr, _) = read_response(&mut c, "l1");
    assert!(lr.payload["runs"].as_array().unwrap().is_empty(), "{:?}", lr.payload);
}

#[test]
fn list_runs_shows_suspended_then_removes_finished() {
    // 运行注册表经控制面暴露：挂起的运行保持可寻址（status=suspended），
    // 终态（finished）后从活跃列表摘除——多 Agent 寻址的前提。
    let m = Arc::new(Manifest::parse(WRITER_MANIFEST).unwrap());
    let server = PipelineServer::start_with(m, "127.0.0.1:0", None).unwrap();
    start_writer_plugin(server.local_addr());
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));

    write_frame(&mut c, &request("r1", "run", json!({ "input": "please save" }))).unwrap();
    let (r, _) = read_response(&mut c, "r1");
    assert_eq!(r.payload["status"], "suspended");
    let run_id = r.payload["run_id"].as_str().unwrap().to_string();

    write_frame(&mut c, &request("l1", "list_runs", json!({}))).unwrap();
    let (lr, _) = read_response(&mut c, "l1");
    let runs = lr.payload["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "挂起运行应可见: {runs:?}");
    assert_eq!(runs[0]["run_id"], run_id.as_str());
    assert_eq!(runs[0]["status"], "suspended");
    assert_eq!(runs[0]["profile"], "default");
    assert!(runs[0]["parent_run_id"].is_null());

    write_frame(&mut c, &request("r2", "resume", json!({ "resume_token": r.payload["resume_token"], "approve": true }))).unwrap();
    let (done, _) = read_response(&mut c, "r2");
    assert_eq!(done.payload["status"], "finished");

    write_frame(&mut c, &request("l2", "list_runs", json!({}))).unwrap();
    let (lr2, _) = read_response(&mut c, "l2");
    assert_eq!(lr2.payload["runs"].as_array().unwrap().len(), 0, "终态运行应摘除: {:?}", lr2.payload);
}

#[test]
fn resume_with_missing_fields_is_a_bad_request() {
    let server = start_server(None);
    start_fake_plugin(server.local_addr(), "");
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));
    write_frame(&mut c, &request("r1", "resume", json!({ "approve": true }))).unwrap();
    assert_eq!(read_response(&mut c, "r1").0.error.unwrap().code, "bad_request");
    write_frame(&mut c, &request("r2", "resume", json!({ "resume_token": "x:y" }))).unwrap();
    assert_eq!(read_response(&mut c, "r2").0.error.unwrap().code, "bad_request");
}

#[test]
fn scratch_and_sessions_work_over_the_control_connection() {
    let server = start_server(None);
    start_fake_plugin(server.local_addr(), "");
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));

    write_frame(&mut c, &request("a", "run", json!({ "input": "one" }))).unwrap();
    let (first, _) = read_response(&mut c, "a");
    let session = first.payload["session_id"].as_str().unwrap().to_string();

    write_frame(&mut c, &request("b", "scratch_put", json!({ "session_id": session, "namespace": "outer", "value": { "n": 1 } }))).unwrap();
    assert!(read_response(&mut c, "b").0.error.is_none());

    // 同一会话里的第二个根运行，session_id 保持不变。
    write_frame(&mut c, &request("c", "run", json!({ "input": "two", "session_id": session }))).unwrap();
    let (second, _) = read_response(&mut c, "c");
    assert_eq!(second.payload["session_id"], session.as_str());
    assert_ne!(second.payload["run_id"], first.payload["run_id"]);

    write_frame(&mut c, &request("d", "scratch_get", json!({ "session_id": session, "namespace": "outer" }))).unwrap();
    assert_eq!(read_response(&mut c, "d").0.payload["value"], json!({ "n": 1 }));
    write_frame(&mut c, &request("e", "scratch_get", json!({ "session_id": session, "namespace": "absent" }))).unwrap();
    assert!(read_response(&mut c, "e").0.payload["value"].is_null());

    let too_big = "x".repeat(70 * 1024);
    write_frame(&mut c, &request("f", "scratch_put", json!({ "session_id": session, "namespace": "big", "value": too_big }))).unwrap();
    assert_eq!(read_response(&mut c, "f").0.error.unwrap().code, "scratch_limit");
}

#[test]
fn unknown_profile_over_control_is_a_run_failure() {
    let server = start_server(None);
    start_fake_plugin(server.local_addr(), "");
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control" }));
    write_frame(&mut c, &request("a", "run", json!({ "input": "x", "profile": "ghost" }))).unwrap();
    let r = read_response(&mut c, "a").0;
    assert_eq!(r.error.unwrap().code, "run_failed");
}

#[test]
fn control_runs_concurrently() {
    let server = start_server(Some("secret"));
    let (plugin, ack) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "plugin": "fake", "token": "secret",
                "capabilities": { "multiplex": true }, "max_in_flight": 2,
                "implements": [ { "slot": "llm", "mode": "replace" } ] }),
    );
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 1);
    let mut reader = plugin.try_clone().unwrap();
    let writer = Arc::new(std::sync::Mutex::new(plugin));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let peak2 = peak.clone();
    thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut reader) {
            let writer = writer.clone();
            let in_flight = in_flight.clone();
            let peak = peak2.clone();
            thread::spawn(move || {
                if req.slot == "llm" {
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(300));
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                }
                let payload = json!({ "message": { "role": "assistant", "content": "done" } });
                if let Ok(mut w) = writer.lock() {
                    let _ = write_frame(&mut *w, &env(Kind::Response, &req.id, payload));
                }
            });
        }
    });
    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control", "token": "secret" }));

    write_frame(&mut c, &request("r1", "run", json!({ "input": "one" }))).unwrap();
    write_frame(&mut c, &request("r2", "run", json!({ "input": "two" }))).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    while seen.len() < 2 {
        let frame = read_frame(&mut c).unwrap().unwrap();
        if frame.kind == Kind::Event {
            continue;
        }
        if frame.kind == Kind::Response {
            assert!(frame.error.is_none(), "{:?}", frame.error);
            seen.insert(frame.id.clone());
        }
    }
    assert!(peak.load(Ordering::SeqCst) >= 2, "两个 run 应同时在途模型调用");
}

#[test]
fn control_continue_session_loads_prior_messages() {
    let server = start_server(Some("secret"));
    // 插件把收到的全部消息拼进回答：第二轮能看到第一轮的 user/assistant 才说明历史被加载。
    let (mut plugin, ack) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "plugin": "fake", "token": "secret",
                "implements": [ { "slot": "llm", "mode": "replace" } ] }),
    );
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 1);
    thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut plugin) {
            let msgs = req.payload["messages"].as_array().unwrap();
            let joined = msgs.iter()
                .map(|m| m["content"].as_str().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("|");
            let payload = json!({ "message": { "role": "assistant", "content": format!("history:{joined}") } });
            write_frame(&mut plugin, &env(Kind::Response, &req.id, payload)).unwrap();
        }
    });

    let (mut c, _) = hello(server.local_addr(), json!({ "protocol": 1, "role": "control", "token": "secret" }));
    write_frame(&mut c, &request("s1", "run", json!({
        "input": "first", "session_id": "s-continue", "continue_session": true
    }))).unwrap();
    let (first, _) = read_response(&mut c, "s1");
    assert!(first.payload["answer"].as_str().unwrap().contains("first"));

    write_frame(&mut c, &request("s2", "run", json!({
        "input": "second", "session_id": "s-continue", "continue_session": true
    }))).unwrap();
    let (second, _) = read_response(&mut c, "s2");
    let answer = second.payload["answer"].as_str().unwrap();
    assert!(answer.contains("first"), "第二轮应加载第一轮历史: {answer}");
    assert!(answer.contains("second"));
}

// ---------------------------------------------------------------- 控制连接重连 / 请求幂等 / attach

/// 计数版假插件：记录模型调用次数；delay 用于制造“运行中控制连接断开”的窗口。
fn start_counting_plugin(addr: SocketAddr, delay: Duration) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let (mut s, ack) = hello(
        addr,
        json!({ "protocol": 1, "plugin": "fake", "implements": [ { "slot": "llm", "mode": "replace" } ] }),
    );
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 1);
    thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut s) {
            counter.fetch_add(1, Ordering::SeqCst);
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            let msgs = req.payload["messages"].as_array().unwrap();
            let last = msgs
                .iter()
                .rev()
                .find(|m| m["role"] == "user" || m["role"] == "tool")
                .map(|m| m["content"].as_str().unwrap_or(""))
                .unwrap_or("");
            let payload = json!({ "message": { "role": "assistant", "content": format!("fake: {last}") } });
            write_frame(&mut s, &env(Kind::Response, &req.id, payload)).unwrap();
        }
    });
    calls
}

#[test]
fn duplicate_run_request_is_idempotent() {
    let server = start_server(None);
    let calls = start_counting_plugin(server.local_addr(), Duration::ZERO);
    let (mut c, _) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "role": "control", "session_id": "s-dup" }),
    );
    let payload = json!({ "input": "hello" });
    write_frame(&mut c, &request("r1", "run", payload.clone())).unwrap();
    let (first, _) = read_response(&mut c, "r1");
    assert!(first.error.is_none(), "{:?}", first.error);

    // 同一连接上原样重放：必须返回同一 run/answer，且不重新调用模型。
    write_frame(&mut c, &request("r1", "run", payload)).unwrap();
    let (second, _) = read_response(&mut c, "r1");
    assert!(second.error.is_none(), "{:?}", second.error);
    assert_eq!(second.payload["answer"], first.payload["answer"]);
    assert_eq!(second.payload["run_id"], first.payload["run_id"]);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "重放请求不得重复执行模型调用");
}

#[test]
fn conflicting_duplicate_request_is_rejected() {
    let server = start_server(None);
    let calls = start_counting_plugin(server.local_addr(), Duration::ZERO);
    let (mut c, _) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "role": "control", "session_id": "s-conflict" }),
    );
    write_frame(&mut c, &request("r1", "run", json!({ "input": "hello" }))).unwrap();
    assert!(read_response(&mut c, "r1").0.error.is_none());

    write_frame(&mut c, &request("r1", "run", json!({ "input": "different" }))).unwrap();
    let (resp, _) = read_response(&mut c, "r1");
    assert_eq!(resp.error.unwrap().code, "duplicate_request");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn control_reconnect_reattaches_inflight_run_without_duplicate_execution() {
    let server = start_server(None);
    server.control_hub().set_grace(Duration::from_secs(3));
    let calls = start_counting_plugin(server.local_addr(), Duration::from_millis(300));

    let (mut c1, ack1) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "role": "control", "session_id": "s-reconnect" }),
    );
    assert_eq!(ack1.payload["resumable"], true);
    let payload = json!({ "input": "hello" });
    write_frame(&mut c1, &request("r1", "run", payload.clone())).unwrap();
    thread::sleep(Duration::from_millis(50));
    drop(c1); // 模拟控制连接闪断：运行线程继续，基座进入宽限

    thread::sleep(Duration::from_millis(50));
    let (mut c2, ack2) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "role": "control", "session_id": "s-reconnect" }),
    );
    assert!(ack2.payload.get("error").is_none(), "{:?}", ack2.payload);
    // 入口用原请求 id + 原 payload 重放；内核应等待原运行而不是再起一个。
    write_frame(&mut c2, &request("r1", "run", payload)).unwrap();
    let (resp, _) = read_response(&mut c2, "r1");
    assert!(resp.error.is_none(), "{:?}", resp.error);
    assert_eq!(resp.payload["answer"], "fake: hello");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "重连重放不得重复执行模型调用");

    write_frame(&mut c2, &request("s", "shutdown", json!({}))).unwrap();
    assert!(read_response(&mut c2, "s").0.error.is_none());
}

#[test]
fn two_control_connections_do_not_cross_responses() {
    let server = start_server(None);
    start_fake_plugin(server.local_addr(), "");
    let (mut c1, _) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "role": "control", "session_id": "s-c1" }),
    );
    let (mut c2, _) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "role": "control", "session_id": "s-c2" }),
    );

    // 非 run 响应：必须回到发起请求的那条连接（共享 link 写端会串线）。
    write_frame(&mut c1, &request("a1", "status", json!({}))).unwrap();
    write_frame(&mut c2, &request("b1", "status", json!({}))).unwrap();
    assert!(read_response(&mut c1, "a1").0.error.is_none());
    assert!(read_response(&mut c2, "b1").0.error.is_none());

    // 并发 run：响应同样按连接归属。
    write_frame(&mut c1, &request("r1", "run", json!({ "input": "one" }))).unwrap();
    write_frame(&mut c2, &request("r2", "run", json!({ "input": "two" }))).unwrap();
    let (resp1, _) = read_response(&mut c1, "r1");
    let (resp2, _) = read_response(&mut c2, "r2");
    assert!(resp1.error.is_none(), "{:?}", resp1.error);
    assert!(resp2.error.is_none(), "{:?}", resp2.error);
    assert_eq!(resp1.payload["answer"], "fake: one");
    assert_eq!(resp2.payload["answer"], "fake: two");
}

#[test]
fn attach_by_request_id_while_running_reports_running() {
    let server = start_server(None);
    let calls = start_counting_plugin(server.local_addr(), Duration::from_millis(300));
    let (mut c, _) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "role": "control", "session_id": "s-attach-running" }),
    );
    write_frame(&mut c, &request("r1", "run", json!({ "input": "hello" }))).unwrap();
    thread::sleep(Duration::from_millis(30));
    // 只知道请求 id、运行还没结束：attach 应返回 running + 已产生的事件，而不是报错。
    write_frame(
        &mut c,
        &request("a1", "attach", json!({ "request_id": "r1", "last_event_seq": 0 })),
    )
    .unwrap();
    let (attach, _) = read_response(&mut c, "a1");
    assert!(attach.error.is_none(), "{:?}", attach.error);
    assert_eq!(attach.payload["status"], "running");
    // 事件可能尚未产生（run 刚登记）；补发完整性由 attach_returns_cached_result 覆盖。
    assert!(attach.payload["events"].is_array());

    let (run, _) = read_response(&mut c, "r1");
    assert!(run.error.is_none(), "{:?}", run.error);
    assert_eq!(run.payload["answer"], "fake: hello");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn attach_returns_cached_result_and_replays_events() {
    let server = start_server(None);
    let calls = start_counting_plugin(server.local_addr(), Duration::ZERO);
    let (mut c, _) = hello(
        server.local_addr(),
        json!({ "protocol": 1, "role": "control", "session_id": "s-attach" }),
    );
    write_frame(&mut c, &request("r1", "run", json!({ "input": "hello" }))).unwrap();
    let (run, _) = read_response(&mut c, "r1");
    assert!(run.error.is_none());

    write_frame(
        &mut c,
        &request("a1", "attach", json!({ "request_id": "r1", "last_event_seq": 0 })),
    )
    .unwrap();
    let (attach, _) = read_response(&mut c, "a1");
    assert!(attach.error.is_none(), "{:?}", attach.error);
    assert_eq!(attach.payload["status"], "finished");
    assert_eq!(attach.payload["result"]["answer"], "fake: hello");
    assert_eq!(attach.payload["truncated"], false);
    let events = attach.payload["events"].as_array().unwrap();
    assert!(events.len() >= 2, "attach 应重放 run_started..run_finished，实际 {}", events.len());
    assert_eq!(events.first().unwrap()["type"], "run_started");
    assert_eq!(events.last().unwrap()["type"], "run_finished");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
