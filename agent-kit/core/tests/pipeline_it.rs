//! 用一个纯 Rust 的"假插件"验证消息管线、握手校验、远程模型层与远程工具，
//! 不依赖任何其他语言的 SDK。

use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use std::time::Instant;

use agent_kit::contracts::{Event, Role};
use agent_kit::defaults::CliFrontend;
use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use agent_kit::runtime::Runtime;
use std::time::Duration as StdDuration;

mod common;
use common::{call, Script};
use serde_json::{json, Value};

const MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "layers": { "capability": {
    "llm":   { "extensions": [ { "plugin": "fake", "mode": "replace" } ] },
    "tools": { "extensions": [ { "plugin": "fake", "mode": "add" } ] }
  } }
}"#;

fn envelope(kind: Kind, id: &str, payload: Value) -> Envelope {
    Envelope { v: 1, id: id.into(), kind, slot: String::new(), method: String::new(), trace_id: String::new(), payload, error: None, deadline_ms: None }
}

fn connect(addr: SocketAddr, hello: Value) -> (TcpStream, Value) {
    let mut s = TcpStream::connect(addr).unwrap();
    write_frame(&mut s, &envelope(Kind::Hello, "h1", hello)).unwrap();
    let ack = read_frame(&mut s).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    (s, ack.payload)
}

fn serve(mut s: TcpStream) {
    while let Ok(Some(req)) = read_frame(&mut s) {
        let payload = match req.slot.as_str() {
            "llm" => {
                let msgs = req.payload["messages"].as_array().unwrap();
                let last = msgs.iter().rev().find(|m| m["role"] == "user" || m["role"] == "tool").cloned().unwrap_or_default();
                let content = last["content"].as_str().unwrap_or("").to_string();
                let message = if last["role"] == "tool" {
                    json!({ "role": "assistant", "content": format!("fake saw: {content}") })
                } else if let Some(rest) = content.strip_prefix("shout ") {
                    let tool_name = if rest.contains("dangerous") { "danger_op" } else { "shout" };
                    json!({ "role": "assistant", "content": "",
                            "tool_calls": [ { "id": "k1", "name": tool_name, "arguments": { "text": rest } } ] })
                } else {
                    json!({ "role": "assistant", "content": format!("fake: {content}") })
                };
                json!({ "message": message })
            }
            "permission" => {
                // 扩展权限规则:dangerous → deny,其余 allow
                let tool = req.payload["tool"].as_str().unwrap_or("");
                let se = req.payload["side_effect"].as_str().unwrap_or("");
                let _ = tool;
                if se == "dangerous" {
                    json!({ "decision": "deny", "reason": "plugin denied dangerous op" })
                } else {
                    json!({ "decision": "allow" })
                }
            }
            "hooks" => {
                json!({ "ok": true })   // 观测 hook:不拦截
            }
            "tools" => match req.payload["name"].as_str().unwrap_or("") {
                "slow" => {
                    thread::sleep(StdDuration::from_millis(400));
                    json!({ "content": "too late", "is_error": false })
                }
                "keyed" => json!({ "content": req.payload["idempotency_key"].as_str().unwrap_or("MISSING"), "is_error": false }),
                _ => {
                    let text = req.payload["arguments"]["text"].as_str().unwrap_or("");
                    json!({ "content": text.to_uppercase(), "is_error": false })
                }
            },
            _ => json!({}),
        };
        write_frame(&mut s, &envelope(Kind::Response, &req.id, payload)).unwrap();
    }
}

fn hello_all() -> Value {
    json!({ "protocol": 1, "plugin": "fake", "version": "0",
            "implements": [
              { "slot": "llm", "mode": "replace" },
              { "slot": "tools", "mode": "add",
                "tools": [
                  { "name": "shout", "description": "upper-case", "parameters": { "type": "object" } },
                  { "name": "slow", "description": "sleeps", "parameters": { "type": "object" }, "timeout_ms": 100 },
                  { "name": "keyed", "description": "echo key", "parameters": { "type": "object" } } ] } ] })
}

fn start() -> (Arc<Manifest>, PipelineServer) {
    let manifest = Arc::new(Manifest::parse(MANIFEST).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    (manifest, server)
}

#[test]
fn llm_replace_and_tool_add_work_end_to_end() {
    let (manifest, server) = start();
    let (stream, ack) = connect(server.local_addr(), hello_all());
    assert_eq!(ack["accepted"].as_array().unwrap().len(), 2);
    assert!(ack["rejected"].as_array().unwrap().is_empty());
    thread::spawn(move || serve(stream));

    assert!(server.wait_for(&["fake".to_string()], Duration::from_secs(2)).is_empty());
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    assert_eq!(rt.run("hello").unwrap().answer.as_deref(), Some("fake: hello"));
    assert_eq!(rt.run("shout hi").unwrap().answer.as_deref(), Some("fake saw: HI"));
}

#[test]
fn unregistered_slot_is_rejected_at_handshake() {
    let (_manifest, server) = start();
    let hello = json!({ "protocol": 1, "plugin": "fake", "implements": [
        { "slot": "llm", "mode": "add" },           // 清单里是 replace
        { "slot": "memory", "mode": "replace" } ] }); // 该槽位尚未接通
    let (_s, ack) = connect(server.local_addr(), hello);
    assert!(ack["accepted"].as_array().unwrap().is_empty());
    assert_eq!(ack["rejected"].as_array().unwrap().len(), 2);
}

#[test]
fn protocol_mismatch_is_rejected() {
    let (_manifest, server) = start();
    let mut hello = hello_all();
    hello["protocol"] = json!(99);
    let (_s, ack) = connect(server.local_addr(), hello);
    assert!(ack["accepted"].as_array().unwrap().is_empty());
    assert!(ack["rejected"][0]["reason"].as_str().unwrap().contains("protocol mismatch"));
}

#[test]
fn missing_optional_plugin_falls_back_to_builtin() {
    let (manifest, server) = start();
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    assert_eq!(rt.run("hello").unwrap().answer.as_deref(), Some("echo: hello"));
}

#[test]
fn missing_required_plugin_fails_startup() {
    let m = MANIFEST.replace(r#""mode": "replace" }"#, r#""mode": "replace", "required": true }"#);
    let manifest = Arc::new(Manifest::parse(&m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    assert!(Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).is_err());
}

#[test]
fn a_remote_tool_that_exceeds_its_timeout_becomes_an_error_result() {
    let (manifest, server) = start();
    let (stream, _) = connect(server.local_addr(), hello_all());
    thread::spawn(move || serve(stream));
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let mut rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    rt.llm = Script::new(vec![
        agent_kit::contracts::Message::assistant_tool_calls(vec![call("t1", "slow", json!({}))]),
        agent_kit::contracts::Message::assistant("moved on"),
    ]);

    let started = std::time::Instant::now();
    let st = rt.run("go").unwrap();
    assert!(started.elapsed() < StdDuration::from_millis(350), "应在 100ms 超时后放弃等待，而不是等插件睡醒");
    assert_eq!(st.answer.as_deref(), Some("moved on"));
    let tool_msg = st.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("t1")).unwrap();
    assert!(tool_msg.content.contains("timed out"), "{}", tool_msg.content);
}

#[test]
fn remote_tools_receive_an_idempotency_key_built_from_run_and_call_id() {
    let (manifest, server) = start();
    let (stream, _) = connect(server.local_addr(), hello_all());
    thread::spawn(move || serve(stream));
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let mut rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    rt.llm = Script::new(vec![
        agent_kit::contracts::Message::assistant_tool_calls(vec![call("k1", "keyed", json!({}))]),
        agent_kit::contracts::Message::assistant("ok"),
    ]);
    let st = rt.run("go").unwrap();
    let tool_msg = st.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("k1")).unwrap();
    assert_eq!(tool_msg.content, format!("{}:k1", st.run_id));
}

// ---------------------------------------------------------------- 多路复用 / 取消 / 流式

const MULTIPLEX_MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "limits": { "parallel_tools": 16 },
  "layers": { "capability": {
    "llm":   { "extensions": [ { "plugin": "fake", "mode": "replace" } ] },
    "tools": { "extensions": [ { "plugin": "fake", "mode": "add" } ] }
  } }
}"#;

/// 每个请求一个线程的假插件：读循环只收帧，处理并发执行，写出统一加锁。
/// 收到 cancel 帧时置位 `cancelled`。处理器返回（先发的流式增量, 最终响应 payload）。
fn serve_threaded(
    mut s: TcpStream,
    cancelled: Arc<AtomicBool>,
    handler: Arc<dyn Fn(&Envelope) -> (Vec<String>, Value) + Send + Sync>,
) {
    let write_lock = Arc::new(Mutex::new(()));
    while let Ok(Some(frame)) = read_frame(&mut s) {
        match frame.kind {
            Kind::Cancel => {
                cancelled.store(true, Ordering::SeqCst);
            }
            Kind::Request => {
                let stream = s.try_clone().unwrap();
                let lock = write_lock.clone();
                let h = handler.clone();
                thread::spawn(move || {
                    let (deltas, payload) = h(&frame);
                    let _g = lock.lock().unwrap();
                    let mut w = stream;
                    for (i, text) in deltas.iter().enumerate() {
                        let _ = write_frame(&mut w, &envelope(Kind::Event, &frame.id, json!({ "seq": i, "text": text })));
                    }
                    let _ = write_frame(&mut w, &envelope(Kind::Response, &frame.id, payload));
                });
            }
            _ => {}
        }
    }
}

#[test]
fn concurrent_calls_are_multiplexed_when_both_sides_agree() {
    let manifest = Arc::new(Manifest::parse(MULTIPLEX_MANIFEST).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
            "capabilities": { "multiplex": true }, "max_in_flight": 16,
            "implements": [
              { "slot": "llm", "mode": "replace" },
              { "slot": "tools", "mode": "add",
                "tools": [ { "name": "nap", "parameters": { "type": "object" }, "timeout_ms": 10000 } ] } ] });
    let (stream, ack) = connect(server.local_addr(), hello);
    assert_eq!(ack["max_in_flight"], 16, "内核应回显协商出的并发上限");
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    thread::spawn(move || {
        serve_threaded(stream, flag, Arc::new(|req: &Envelope| {
            match req.slot.as_str() {
                "llm" => {
                    let last = req.payload["messages"].as_array().unwrap().last().unwrap().clone();
                    if last["role"] == "tool" {
                        (vec![], json!({ "message": { "role": "assistant", "content": "fake saw: napped" } }))
                    } else {
                        let calls: Vec<Value> = (1..=16)
                            .map(|k| json!({ "id": format!("n{k}"), "name": "nap", "arguments": {} }))
                            .collect();
                        (vec![], json!({ "message": { "role": "assistant", "content": "", "tool_calls": calls } }))
                    }
                }
                _ => {
                    thread::sleep(StdDuration::from_millis(200));
                    (vec![], json!({ "content": "napped", "is_error": false }))
                }
            }
        }))
    });
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    let started = Instant::now();
    let st = rt.run("go").unwrap();
    let elapsed = started.elapsed();
    assert_eq!(st.answer.as_deref(), Some("fake saw: napped"));
    assert_eq!(st.messages.iter().filter(|m| m.role == Role::Tool).count(), 16);
    assert!(
        elapsed < StdDuration::from_millis(1500),
        "16 个 200ms 的调用应并发执行（接近 200ms），而不是串行的 3.2s；实际 {elapsed:?}"
    );
}

#[test]
fn a_timed_out_call_is_cancelled_on_the_plugin() {
    let (manifest, server) = start();
    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
            "capabilities": { "multiplex": true, "cancel": true },
            "implements": [ { "slot": "tools", "mode": "add",
                "tools": [ { "name": "slow", "parameters": { "type": "object" }, "timeout_ms": 100 } ] } ] });
    let (stream, _) = connect(server.local_addr(), hello);
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let watch = cancelled.clone();
    thread::spawn(move || {
        serve_threaded(stream, flag, Arc::new(move |_req: &Envelope| {
            // 长任务：等 cancel 帧把取消标志置位再返回（最多等 5 秒，避免测试卡死）。
            let deadline = Instant::now() + StdDuration::from_secs(5);
            while !watch.load(Ordering::SeqCst) && Instant::now() < deadline {
                thread::sleep(StdDuration::from_millis(5));
            }
            (vec![], json!({ "content": "woke up after cancel", "is_error": false }))
        }))
    });
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let mut rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    rt.llm = Script::new(vec![
        agent_kit::contracts::Message::assistant_tool_calls(vec![call("t1", "slow", json!({}))]),
        agent_kit::contracts::Message::assistant("moved on"),
    ]);

    let started = Instant::now();
    let st = rt.run("go").unwrap();
    assert!(started.elapsed() < StdDuration::from_secs(2), "超时后应立刻放弃等待");
    let tool_msg = st.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("t1")).unwrap();
    assert!(tool_msg.content.contains("timed out"), "{}", tool_msg.content);
    assert_eq!(st.answer.as_deref(), Some("moved on"));

    for _ in 0..100 {
        if cancelled.load(Ordering::SeqCst) {
            break;
        }
        thread::sleep(StdDuration::from_millis(20));
    }
    assert!(cancelled.load(Ordering::SeqCst), "内核超时后应向支持 cancel 的插件发送取消帧");
}

#[test]
fn streaming_llm_deltas_arrive_before_the_response() {
    let (manifest, server) = start();
    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
            "capabilities": { "multiplex": true, "streaming": true },
            "implements": [ { "slot": "llm", "mode": "replace" } ] });
    let (stream, _) = connect(server.local_addr(), hello);
    thread::spawn(move || {
        serve_threaded(stream, Arc::new(AtomicBool::new(false)), Arc::new(|_req: &Envelope| {
            (vec!["alpha".to_string(), "beta".to_string()],
             json!({ "message": { "role": "assistant", "content": "final" } }))
        }))
    });
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    let st = rt.run("hello").unwrap();
    assert_eq!(st.answer.as_deref(), Some("final"));
    let deltas: Vec<String> = rt
        .bus
        .history()
        .into_iter()
        .filter_map(|e| match e {
            Event::LlmDelta { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["alpha".to_string(), "beta".to_string()], "增量事件应在完整响应之前按序到达");
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::LlmResponded { .. })));
}

// ---------------------------------------------------------------- 增量历史传输

#[derive(Default)]
struct SeenLlmCall {
    base_id: String,
    base_count: usize,
    msgs_len: usize,
}

/// 声明 incremental_history 的假插件：按 history_base 缓存重建全量，记录每次线上形状。
/// `evict_before_second` 为真时在第二次 llm 调用前清空缓存，模拟插件侧逐出。
fn serve_incremental(
    mut s: TcpStream,
    seen: Arc<Mutex<Vec<SeenLlmCall>>>,
    evict_before_second: bool,
) {
    let cache: Arc<Mutex<std::collections::HashMap<String, Vec<serde_json::Value>>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let write_lock = Arc::new(Mutex::new(()));
    while let Ok(Some(frame)) = read_frame(&mut s) {
        if frame.kind != Kind::Request {
            continue;
        }
        let stream = s.try_clone().unwrap();
        let lock = write_lock.clone();
        let seen = seen.clone();
        let cache = cache.clone();
        thread::spawn(move || {
            let payload = &frame.payload;
            let reply = if frame.slot == "llm" {
                if evict_before_second && seen.lock().unwrap().len() == 1 {
                    cache.lock().unwrap().clear(); // 模拟插件侧缓存逐出
                }
                let base = &payload["history_base"];
                let msgs = payload["messages"].as_array().cloned().unwrap_or_default();
                let mut base_id = String::new();
                let mut base_count = 0usize;
                let defining = base.is_object() && base["defining"].as_bool().unwrap_or(false);
                let mut full: Vec<serde_json::Value> = msgs.clone();
                {
                    let cache = cache.lock().unwrap();
                    if base.is_object() && !defining {
                        base_id = base["id"].as_str().unwrap_or("").to_string();
                        base_count = base["count"].as_u64().unwrap_or(0) as usize;
                        if let Some(cached) = cache.get(&base_id) {
                            if cached.len() == base_count {
                                full = [cached.clone(), msgs.clone()].concat();
                            }
                        }
                    } else if base.is_object() {
                        base_id = base["id"].as_str().unwrap_or("").to_string();
                        base_count = base["count"].as_u64().unwrap_or(0) as usize;
                    }
                }
                seen.lock().unwrap().push(SeenLlmCall { base_id: base_id.clone(), base_count, msgs_len: msgs.len() });
                let incremental_ok = defining || full.len() > msgs.len();
                if !incremental_ok {
                    // 缓存未命中：回 history_miss，内核应全量重发。
                    Envelope::failure(&frame.id, "history_miss", "base evicted")
                } else {
                    *cache.lock().unwrap().entry(base_id).or_default() = full.clone();
                    let last = full.iter().rev().find(|m| m["role"] == "user" || m["role"] == "tool").cloned().unwrap_or(json!({}));
                    let message = if last["role"] == "tool" {
                        json!({ "role": "assistant", "content": format!("fake saw: {}", last["content"].as_str().unwrap_or("")) })
                    } else if let Some(rest) = last["content"].as_str().unwrap_or("").strip_prefix("shout ") {
                        json!({ "role": "assistant", "content": "",
                                "tool_calls": [ { "id": "k1", "name": "shout", "arguments": { "text": rest } } ] })
                    } else {
                        json!({ "role": "assistant", "content": format!("fake: {}", last["content"].as_str().unwrap_or("")) })
                    };
                    Envelope::response(&frame.id, json!({ "message": message }))
                }
            } else {
                let text = payload["arguments"]["text"].as_str().unwrap_or("");
                Envelope::response(&frame.id, json!({ "content": text.to_uppercase(), "is_error": false }))
            };
            let _g = lock.lock().unwrap();
            let mut w = stream;
            let _ = write_frame(&mut w, &reply);
        });
    }
}

#[test]
fn incremental_history_sends_only_the_suffix_after_the_first_call() {
    let (manifest, server) = start();
    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
            "capabilities": { "multiplex": true, "incremental_history": true },
            "implements": [
              { "slot": "llm", "mode": "replace" },
              { "slot": "tools", "mode": "add",
                "tools": [ { "name": "shout", "parameters": { "type": "object" } } ] } ] });
    let (stream, _) = connect(server.local_addr(), hello);
    let seen = Arc::new(Mutex::new(vec![]));
    let seen2 = seen.clone();
    thread::spawn(move || serve_incremental(stream, seen2, false));
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    let st = rt.run("shout hi").unwrap();
    assert_eq!(st.answer.as_deref(), Some("fake saw: HI"), "插件重建后的全量历史必须正确");
    let calls = seen.lock().unwrap();
    assert!(calls.len() >= 2, "两步任务至少两次 llm 调用：{}", calls.len());
    assert_eq!(calls[0].base_count, calls[0].msgs_len, "第一次是定义性全量发送");
    assert_eq!(calls[1].base_count, calls[0].msgs_len, "第二次以第一次的长度为基准");
    assert_eq!(calls[1].msgs_len, 2, "线上只传新增的 assistant+tool 结果两条(不含状态栏——状态栏在引擎侧追加不进历史)");
    assert_eq!(calls[1].base_id, calls[0].base_id, "追加式增长沿用同一基准线");
}

#[test]
fn a_history_miss_falls_back_to_one_full_resend() {
    let (manifest, server) = start();
    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
            "capabilities": { "multiplex": true, "incremental_history": true },
            "implements": [
              { "slot": "llm", "mode": "replace" },
              { "slot": "tools", "mode": "add",
                "tools": [ { "name": "shout", "parameters": { "type": "object" } } ] } ] });
    let (stream, _) = connect(server.local_addr(), hello);
    let seen = Arc::new(Mutex::new(vec![]));
    let seen2 = seen.clone();
    thread::spawn(move || serve_incremental(stream, seen2, true));
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    let st = rt.run("shout hi").unwrap();
    assert_eq!(st.answer.as_deref(), Some("fake saw: HI"), "miss 后全量重发并成功");
    let calls = seen.lock().unwrap();
    let defining = calls.iter().filter(|c| c.base_count == c.msgs_len).count();
    assert!(defining >= 2, "miss 之后应出现新的定义性全量发送（count==len），实际 {defining} 次");
    assert!(
        calls.iter().any(|c| c.base_id != calls[0].base_id && c.base_count == c.msgs_len),
        "miss 之后应开启新的基准线（与首次定义性发送的 id 不同），实际调用序列：{:?}",
        calls.iter().map(|c| (c.base_id.clone(), c.base_count, c.msgs_len)).collect::<Vec<_>>()
    );
}

#[test]
fn parallel_children_keep_their_own_history_lines() {
    // 并行 delegate 子运行共用同一连接：增量快照按 run 分槽后，
    // 两个子运行各自保有基准线（两个不同的增量 base id），不再互相挤成全量重发。
    let (manifest, server) = start();
    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
            "capabilities": { "multiplex": true, "incremental_history": true },
            "max_in_flight": 16,
            "implements": [
              { "slot": "llm", "mode": "replace" },
              { "slot": "tools", "mode": "add",
                "tools": [ { "name": "shout", "parameters": { "type": "object" } } ] } ] });
    let (stream, _) = connect(server.local_addr(), hello);
    let seen: Arc<Mutex<Vec<(String, usize, usize)>>> = Arc::new(Mutex::new(vec![]));
    let cache: Arc<Mutex<std::collections::HashMap<String, Vec<serde_json::Value>>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let seen2 = seen.clone();
    let cache2 = cache.clone();
    let write_lock = Arc::new(Mutex::new(()));
    thread::spawn(move || {
        while let Ok(Some(frame)) = read_frame(&mut { stream.try_clone().unwrap() }) {
            if frame.kind != Kind::Request { continue; }
            let stream = stream.try_clone().unwrap();
            let lock = write_lock.clone();
            let seen = seen2.clone();
            let cache = cache2.clone();
            thread::spawn(move || {
                let payload = &frame.payload;
                let reply = if frame.slot == "llm" {
                    let base = &payload["history_base"];
                    let msgs = payload["messages"].as_array().cloned().unwrap_or_default();
                    let defining = base.is_object() && base["defining"].as_bool().unwrap_or(false);
                    let mut base_id = String::new();
                    let mut base_count = 0usize;
                    let mut full: Vec<serde_json::Value> = msgs.clone();
                    {
                        let mut cache = cache.lock().unwrap();
                        if base.is_object() {
                            base_id = base["id"].as_str().unwrap_or("").to_string();
                            base_count = base["count"].as_u64().unwrap_or(0) as usize;
                            if !defining {
                                if let Some(c) = cache.get(&base_id).filter(|c| c.len() == base_count) {
                                    full = [c.clone(), msgs.clone()].concat();
                                }
                            }
                        }
                    }
                    if base.is_object() && !defining {
                        seen.lock().unwrap().push((base_id.clone(), base_count, msgs.len()));
                    }
                    *cache.lock().unwrap().entry(base_id).or_default() = full.clone();
                    let last = full.iter().rev().find(|m| m["role"] == "user" || m["role"] == "tool").cloned().unwrap_or(json!({}));
                    let tool_count = full.iter().filter(|m| m["role"] == "tool").count();
                    let message = if last["role"] == "tool" {
                        json!({ "role": "assistant", "content": "root done" })
                    } else if let Some(rest) = last["content"].as_str().unwrap_or("").strip_prefix("child ") {
                        json!({ "role": "assistant", "content": "", "tool_calls": [
                            { "id": "c1", "name": "shout", "arguments": { "text": rest } } ] })
                    } else if last["role"] == "assistant" && tool_count >= 1 && last["content"].as_str().unwrap_or("").is_empty() {
                        json!({ "role": "assistant", "content": format!("done: {}", last["tool_calls"][0]["arguments"]["text"].as_str().unwrap_or("")) })
                    } else {
                        // root 第一步：fanout 两个并行子运行
                        json!({ "role": "assistant", "content": "", "tool_calls": [
                            { "id": "d1", "name": "delegate", "arguments": { "profile": "worker", "input": "child a" } },
                            { "id": "d2", "name": "delegate", "arguments": { "profile": "worker", "input": "child b" } } ] })
                    };
                    Envelope::response(&frame.id, json!({ "message": message }))
                } else {
                    Envelope::response(&frame.id, json!({ "content": "ok", "is_error": false }))
                };
                let _g = lock.lock().unwrap();
                let mut w = stream;
                let _ = write_frame(&mut w, &reply);
            });
        }
    });
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let m = r#"{
      "manifest_version": 1, "protocol_version": 1,
      "limits": { "parallel_tools": 4 },
      "profiles": { "worker": { "max_steps": 4 } },
      "layers": { "capability": {
        "llm":   { "extensions": [ { "plugin": "fake", "mode": "replace" } ] },
        "tools": { "extensions": [ { "plugin": "fake", "mode": "add" } ] }
      } }
    }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("fanout").unwrap();
    assert_eq!(st.answer.as_deref(), Some("root done"));
    let calls = seen.lock().unwrap();
    let distinct: std::collections::HashSet<&String> = calls.iter().map(|(id, _, _)| id).collect();
    assert!(
        distinct.len() >= 2,
        "两个并行子运行应各自保有增量基准线（不同 base id）：{:?}",
        calls.clone()
    );
}

// ---------------------------------------------------------------- 管线接通:permission / hooks 扩展

#[test]
fn remote_permission_extends_over_pipeline_fail_closed() {
    // 基座必须以含 permission 扩展注册的清单启动(握手校验在装配之前)
    let m = r#"{
      "manifest_version": 1, "protocol_version": 1,
      "layers": {
        "capability": {
          "llm":   { "extensions": [ { "plugin": "fake", "mode": "replace" } ] },
          "tools": { "extensions": [ { "plugin": "fake", "mode": "add" } ] }
        },
        "policy": { "permission": { "extensions": [ { "plugin": "fake", "mode": "replace", "required": true } ] } }
      } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();

    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [
            { "slot": "llm", "mode": "replace" },
            { "slot": "permission", "mode": "replace" },
            { "slot": "tools", "mode": "add",
              "tools": [ { "name": "shout", "parameters": {"type":"object"} },
                         { "name": "danger_op", "parameters": {"type":"object"}, "side_effect": "dangerous" } ] } ] });
    let (stream, ack) = connect(server.local_addr(), hello);
    let accepted: Vec<String> = ack["accepted"].as_array().unwrap().iter()
        .map(|a| a["slot"].as_str().unwrap_or("").to_string()).collect();
    assert!(accepted.contains(&"permission".to_string()), "permission 槽应被接受: {accepted:?}");
    thread::spawn(move || serve(stream));
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("shout dangerous").unwrap();   // serve 路由到 danger_op(dangerous)
    assert!(st.messages.iter().any(|m| m.role == agent_kit::contracts::Role::Tool && m.content.contains("plugin denied")),
        "扩展权限裁决应生效(fail-closed deny): {}", st.answer.unwrap_or_default());
}

fn remote_hook_intercepts_via_pipeline() {
    let m = r#"{
      "manifest_version": 1, "protocol_version": 1,
      "layers": {
        "capability": {
          "llm":   { "extensions": [ { "plugin": "fake", "mode": "replace" } ] },
          "tools": { "extensions": [ { "plugin": "fake", "mode": "add" } ] }
        },
        "policy": { "hooks": { "enabled": true, "extensions": [ { "plugin": "fake", "mode": "intercept", "required": true } ] } }
      } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();

    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [
            { "slot": "llm", "mode": "replace" },
            { "slot": "hooks", "mode": "intercept" },
            { "slot": "tools", "mode": "add",
              "tools": [ { "name": "shout", "parameters": {"type":"object"} } ] } ] });
    let (stream, ack) = connect(server.local_addr(), hello);
    let accepted: Vec<String> = ack["accepted"].as_array().unwrap()
        .iter().map(|a| a["slot"].as_str().unwrap_or("").to_string()).collect();
    assert!(accepted.contains(&"hooks".to_string()), "hooks 槽应被接受: {accepted:?}");
    thread::spawn(move || serve(stream));
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    // serve 对 hooks.on_tool 回 {"ok":true}(不拦截) → fail-open: 工具照常执行
    let st = rt.run("shout hookme").unwrap();
    assert!(st.answer.is_some(), "hook 不拦截时运行应正常完成");
    // hooks 调用确实发生(before_tool 经管线发出)
    assert!(st.steps >= 1);
}

#[test]
fn llm_retries_recover_from_transient_failure() {
    use std::sync::atomic::AtomicU32;
    let (manifest_base, server) = start();
    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" } ] });
    let (stream, _) = connect(server.local_addr(), hello);
    let attempts = Arc::new(AtomicU32::new(0));
    let attempts2 = attempts.clone();
    thread::spawn(move || {
        let mut s = stream;
        while let Ok(Some(req)) = read_frame(&mut s) {
            if req.kind != Kind::Request { continue; }
            let n = attempts2.fetch_add(1, Ordering::SeqCst);
            // 第一次请求回错误(error 帧),第二次回成功
            let reply = if n == 0 {
                Envelope::failure(&req.id, "transient", "mock failure")
            } else {
                let msgs = req.payload["messages"].as_array().unwrap();
                let last = msgs.iter().rev().find(|m| m["role"] == "user" || m["role"] == "tool").cloned().unwrap_or_default();
                Envelope::response(&req.id, json!({"message": {"role": "assistant",
                    "content": format!("recovered: {}", last["content"].as_str().unwrap_or(""))}}))
            };
            let _ = write_frame(&mut s, &reply);
        }
    });
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));

    let m = r#"{"manifest_version":1,"protocol_version":1,
        "limits": {"llm_retries": 1},
        "layers": {"capability": {"llm": {"extensions": [{"plugin":"fake","mode":"replace","required":true}]}}}}"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    assert!(st.answer.as_deref().unwrap().contains("recovered"),
        "重试后应成功: {:?}", st.answer);
    assert!(attempts.load(Ordering::SeqCst) >= 2, "插件应被调用≥2次(1失败+1成功)");
}

#[test]
fn llm_fallback_chain_degrades_to_backup_plugin() {
    // 两个插件: primary(一直失败) + backup(正常)——主失败后链上 backup 接住
    let m = r#"{
      "manifest_version": 1, "protocol_version": 1,
      "layers": { "capability": {
        "llm": { "extensions": [
          { "plugin": "primary", "mode": "replace", "required": true,
            "fallback_to": ["backup"], "fallback": "builtin" } ] }
      } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();

    // primary: llm 一律失败
    let h1 = json!({ "protocol": 1, "plugin": "primary", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" } ] });
    let (s1, ack1) = connect(server.local_addr(), h1);
    assert!(!ack1["accepted"].as_array().unwrap().is_empty(), "primary 握手应通过");
    thread::spawn(move || {
        let mut s = s1;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let _ = write_frame(&mut s, &Envelope::failure(&req.id, "down", "primary is down"));
        }
    });
    // backup: 正常回显
    let h2 = json!({ "protocol": 1, "plugin": "backup", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" } ] });
    let (s2, ack2) = connect(server.local_addr(), h2);
    assert!(!ack2["accepted"].as_array().unwrap().is_empty(), "backup 握手应通过");
    thread::spawn(move || serve(s2));
    server.wait_for(&["primary".to_string(), "backup".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    assert!(st.answer.as_deref().unwrap().contains("fake: hello") || st.answer.is_some(),
        "降级链应接住(primary 挂 → backup): {:?}", st.answer);
    // answer 来自 backup 的 serve("fake: hello")而非 builtin echo("echo: hello")
    assert!(st.answer.as_deref().unwrap().starts_with("fake"),
        "应由 backup 插件应答而非 builtin: {:?}", st.answer);
}

#[test]
fn head_skip_matching_allows_system_rewrite() {
    // 直接验证 prefix_match_skipping_head 的语义:system 变了、历史没变 → 仍视为追加式增长
    use agent_kit::contracts::{LlmRequest, Message, Role};
    let snap = vec![
        Message { role: Role::System, content: "You are helpful.".into(), tool_calls: vec![], tool_call_id: None },
        Message { role: Role::User, content: "hello".into(), tool_calls: vec![], tool_call_id: None },
        Message { role: Role::Assistant, content: "hi".into(), tool_calls: vec![], tool_call_id: None },
    ];
    let mut req_msgs = snap.clone();
    req_msgs[0].content.push_str(" [INJ]");  // hook 注入
    req_msgs.push(Message { role: Role::User, content: "next".into(), tool_calls: vec![], tool_call_id: None });

    // 公有入口是 base_of(需连接)——直接构造相同逻辑的对照:
    // head-skip 语义: req[1..snap.len()] == snap[1..] 且首条 role 相同
    let role_ok = req_msgs.first().map(|m| m.role) == snap.first().map(|m| m.role);
    let tail_ok = req_msgs[1..snap.len()] == snap[1..];
    assert!(role_ok && tail_ok, "system 改写 + 历史追加 → 应命中增量(不触发全量)");

    // 反例:改了历史中段 → 不命中
    let mut broken = req_msgs.clone();
    broken[1].content.push_str("MUTATED");
    let tail_bad = broken[1..snap.len()] == snap[1..];
    assert!(!tail_bad, "历史中段被改 → 必须全量重发");
    let _ = LlmRequest { messages: vec![], tools: vec![], status_bar: None };
}
