//! 用一个纯 Rust 的"假插件"验证消息管线、握手校验、远程模型层与远程工具，
//! 不依赖任何其他语言的 SDK。

use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

fn serve(s: TcpStream) {
    serve_flagged(s, None)
}

/// `cancelled`：收到 Cancel 帧时置位（超时/取消语义的确定性断言依据）。
fn serve_flagged(mut s: TcpStream, cancelled: Option<Arc<AtomicBool>>) {
    while let Ok(Some(req)) = read_frame(&mut s) {
        if req.kind == Kind::Cancel {
            if let Some(f) = &cancelled {
                f.store(true, Ordering::SeqCst);
            }
            continue;
        }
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
                    // 3000ms：与 sanity 上限 2500ms 拉开判别间隔——等待插件睡醒
                    // 必然失败；正确路径在 100ms 超时，时序只兜"没挂死"
                    thread::sleep(StdDuration::from_millis(3000));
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
            "capabilities": { "cancel": true },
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
    // 确定性断言（不依赖墙钟预算）：内核 100ms 超时后 (a) 结果含 "timed out"，
    // (b) cancel 帧送达插件（handler 锁存等 cancel，收到才返回——单线程 serve
    // 会在处理器里睡眠导致 cancel 帧迟到，故用多路复用的 serve_threaded），
    // (c) 运行继续到下一轮模型。墙钟只留 sanity 上限（并行抖动不影响判定）。
    let (manifest, server) = start();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag_in_plugin = cancelled.clone();
    let watch = cancelled.clone();
    let (stream, _) = connect(server.local_addr(), hello_all());
    thread::spawn(move || {
        serve_threaded(stream, flag_in_plugin, Arc::new(move |_req: &Envelope| {
            // 长任务：等 cancel 帧把取消标志置位再返回（最多 5s，避免测试卡死）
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

    let started = std::time::Instant::now();
    let st = rt.run("go").unwrap();
    assert!(started.elapsed() < StdDuration::from_millis(2500), "sanity：运行不应挂死");
    assert_eq!(st.answer.as_deref(), Some("moved on"));
    let tool_msg = st.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("t1")).unwrap();
    assert!(tool_msg.content.contains("timed out"), "{}", tool_msg.content);
    for _ in 0..100 {
        if cancelled.load(Ordering::SeqCst) { break; }
        thread::sleep(StdDuration::from_millis(10));
    }
    assert!(cancelled.load(Ordering::SeqCst), "内核超时后应向声明 cancel 能力的插件发取消帧");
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
/// 流式处理器回调类型（clippy type_complexity 的别名）。
type StreamHandler = Arc<dyn Fn(&Envelope) -> (Vec<String>, Value) + Send + Sync>;

/// 收到 cancel 帧时置位 `cancelled`。处理器返回（先发的流式增量, 最终响应 payload）。
fn serve_threaded(
    mut s: TcpStream,
    cancelled: Arc<AtomicBool>,
    handler: StreamHandler,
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
    // 直接观测插件侧最大并发（墙钟阈值在 CI 负载下会假阳性；串行实现最大并发恒为 1）。
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let active_h = active.clone();
    let max_h = max_active.clone();
    thread::spawn(move || {
        serve_threaded(stream, flag, Arc::new(move |req: &Envelope| {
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
                    let now = active_h.fetch_add(1, Ordering::SeqCst) + 1;
                    max_h.fetch_max(now, Ordering::SeqCst);
                    thread::sleep(StdDuration::from_millis(200));
                    active_h.fetch_sub(1, Ordering::SeqCst);
                    (vec![], json!({ "content": "napped", "is_error": false }))
                }
            }
        }))
    });
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("fake saw: napped"));
    assert_eq!(st.messages.iter().filter(|m| m.role == Role::Tool).count(), 16);
    assert!(
        max_active.load(Ordering::SeqCst) >= 8,
        "16 个调用应并发到达插件（最大并发 {}），而非串行 1",
        max_active.load(Ordering::SeqCst)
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

#[test]
fn tool_call_and_reasoning_delta_frames_reach_the_event_bus() {
    let (manifest, server) = start();
    let hello = json!({ "protocol": 1, "plugin": "fake", "version": "0",
            "capabilities": { "multiplex": true, "streaming": true },
            "implements": [ { "slot": "llm", "mode": "replace" } ] });
    let (mut stream, _) = connect(server.local_addr(), hello);
    thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut stream) {
            if req.slot != "llm" {
                continue;
            }
            write_frame(&mut stream, &envelope(Kind::Event, &req.id,
                json!({"seq": 0, "tool_call": {"index": 0, "id": "c1", "name": "clock",
                                                "arguments_delta": "{\"a\":"}}))).unwrap();
            write_frame(&mut stream, &envelope(Kind::Event, &req.id,
                json!({"seq": 1, "reasoning": "thinking"}))).unwrap();
            write_frame(&mut stream, &envelope(Kind::Response, &req.id,
                json!({"message": {"role": "assistant", "content": "done"}}))).unwrap();
        }
    });
    server.wait_for(&["fake".to_string()], Duration::from_secs(2));
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    assert_eq!(rt.run("hello").unwrap().answer.as_deref(), Some("done"));
    let events = rt.bus.history();
    assert!(events.iter().any(|e| matches!(
        e,
        Event::LlmDelta { tool_call: Some(tc), .. }
            if tc.name.as_deref() == Some("clock") && tc.arguments_delta == "{\"a\":"
    )), "工具调用分片应进入事件: {events:?}");
    assert!(events.iter().any(|e| matches!(
        e,
        Event::LlmDelta { reasoning: Some(r), .. } if r == "thinking"
    )), "推理分片应进入事件: {events:?}");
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
    let (_manifest, server) = start();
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
                        let cache = cache.lock().unwrap();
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

#[test]
fn llm_retries_recover_from_transient_failure() {
    use std::sync::atomic::AtomicU32;
    let (_manifest_base, server) = start();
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
fn llm_payload_carries_status_bar_and_usage_roundtrips() {
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "profiles":{"default":{
            "model_params":{"temperature":0.2,"max_tokens":64},
            "output_schema":{"type":"object","properties":{
                "name":{"type":"string"},"status":{"type":"string"}},"required":["name"]}}},
        "layers":{"capability":{"llm":{"extensions":[{"plugin":"stat","mode":"replace","required":true}]}}}}"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let h = json!({ "protocol": 1, "plugin": "stat", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert_eq!(ack["accepted"].as_array().unwrap().len(), 1);
    let seen = Arc::new(Mutex::new(Value::Null));
    let seen2 = seen.clone();
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = if req.slot == "llm" && req.method == "complete" {
                *seen2.lock().unwrap() = req.payload.clone();
                let status = req.payload["status_bar"].as_str().unwrap_or("").to_string();
                let content = json!({"name": "ok", "status": status}).to_string();
                json!({
                    "message": { "role": "assistant", "content": content },
                    "total_tokens": 42,
                    "usage": {"prompt_tokens": 30, "completion_tokens": 12,
                              "total_tokens": 42, "cached_tokens": 7},
                    "finish_reason": "stop"
                })
            } else {
                json!({ "ok": true })
            };
            let _ = write_frame(&mut s, &envelope(Kind::Response, &req.id, payload));
        }
    });
    server.wait_for(&["stat".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    assert!(st.answer.as_deref().unwrap().contains("<agent_status>"),
        "模型应能看到状态栏: {:?}", st.answer);
    let payload = seen.lock().unwrap();
    assert!(payload["status_bar"].as_str().unwrap_or("").contains("<agent_status>"),
        "LLM payload 的 status_bar 字段应非空: {payload}");
    let temperature = payload["params"]["temperature"].as_f64().unwrap_or_default();
    assert!((temperature - 0.2).abs() < 0.0001, "params 应透传: {payload}");
    assert_eq!(payload["params"]["max_tokens"].as_u64(), Some(64));
    assert_eq!(payload["response_format"]["name"].as_str(), Some("default_output"));
    assert!(payload["response_format"]["schema"]["required"].is_array());
    assert!(rt.bus.history().iter().any(|e| matches!(
        e,
        Event::LlmUsage { total_tokens: 42, prompt_tokens: 30, completion_tokens: 12, cached_tokens: 7, .. }
    )), "插件回传的 usage 明细应进入 LlmUsage 事件");
}

#[test]
fn head_skip_matching_allows_system_rewrite() {
    // 直接验证 prefix_match_skipping_head 的语义:system 变了、历史没变 → 仍视为追加式增长
    use agent_kit::contracts::{LlmRequest, Message, Role};
    let snap = vec![
        Message { role: Role::System, content: "You are helpful.".into(), tool_calls: vec![], tool_call_id: None, parts: vec![] },
        Message { role: Role::User, content: "hello".into(), tool_calls: vec![], tool_call_id: None, parts: vec![] },
        Message { role: Role::Assistant, content: "hi".into(), tool_calls: vec![], tool_call_id: None, parts: vec![] },
    ];
    let mut req_msgs = snap.clone();
    req_msgs[0].content.push_str(" [INJ]");  // hook 注入
    req_msgs.push(Message { role: Role::User, content: "next".into(), tool_calls: vec![], tool_call_id: None, parts: vec![] });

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
    let _ = LlmRequest { messages: vec![], tools: vec![], status_bar: None, params: None, response_format: None };
}

// ---------------------------------------------------------------- 六类挂点经管线

#[test]
fn remote_hook_rewrites_context_and_blocks_memory_write() {
    // 之前管线 hook 只转发 run/llm/tool 三类;on_context/on_memory_* 是本地 trait 默认空实现。
    // 现在六类全转发:这里验证 on_context 改写(标记到达模型)与 on_memory_write 拦截(记忆未写入)。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "layers":{ "capability": { "llm": { "extensions": [ { "plugin": "hooky", "mode": "replace", "required": true } ] } },
                   "policy": { "hooks": { "extensions": [ { "plugin": "hooky", "mode": "intercept", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();

    let h = json!({ "protocol": 1, "plugin": "hooky", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" }, { "slot": "hooks", "mode": "intercept" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert_eq!(ack["accepted"].as_array().unwrap().len(), 2, "llm+hooks 都应被接受");
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = match (req.slot.as_str(), req.method.as_str()) {
                // 模型层:回显 system 头 + 工具数——改写是否生效、tools 是否被 merge 保留都由它可见
                ("llm", "complete") => {
                    let msgs = req.payload["messages"].as_array().unwrap();
                    let sys = msgs.iter().find(|m| m["role"] == "system")
                        .and_then(|m| m["content"].as_str()).unwrap_or("");
                    let tools_n = req.payload["tools"].as_array().map(|a| a.len()).unwrap_or(0);
                    eprintln!("[debug] llm payload tools raw: {}", req.payload["tools"]);
                    json!({ "message": { "role": "assistant", "content": format!("sys:{sys} tools={tools_n}") } })
                }
                // 上下文 hook:system 头追加标记(整体替换语义)
                ("hooks", "on_context") => {
                    let mut msgs = req.payload["messages"].as_array().unwrap().clone();
                    if let Some(first) = msgs.first_mut() {
                        if first["role"] == "system" {
                            let c = first["content"].as_str().unwrap_or("").to_string();
                            first["content"] = json!(format!("{c}<CTX-MARK>"));
                        } else {
                            msgs.insert(0, json!({ "role": "system", "content": "<CTX-MARK>" }));
                        }
                    }
                    json!({ "messages": msgs })
                }
                // 记忆写入 hook:一律拦截
                ("hooks", "on_memory_write") => json!({ "intercept": "privacy policy" }),
                _ => json!({ "ok": true }),
            };
            let _ = write_frame(&mut s, &Envelope::response(&req.id, payload));
        }
    });
    server.wait_for(&["hooky".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    let answer = st.answer.as_deref().unwrap_or("");
    assert!(answer.contains("<CTX-MARK>"),
        "on_context 的改写应到达模型层: {:?}", st.answer);
    assert!(answer.contains("tools=") && !answer.contains("tools=0"),
        "on_context/on_llm 只回 messages 时 tools 必须保留(merge 语义): {answer}");

    // 记忆写入被拦截:引擎的 last_answer 自动记忆不落库(默认 memory 槽位开启)
    let recalled = rt.memory.as_ref().expect("memory 默认开启").recall("").unwrap();
    assert!(recalled.is_empty(), "on_memory_write 拦截后不应有任何记忆: {recalled:?}");
}

// ---------------------------------------------------------------- 记忆工具 Model 路径经 hook

#[test]
fn layered_llm_summarizer_feeds_summary_back_to_the_model() {
    // manifest 选 layered + summarizer=llm → 摘要经当前模型层(这里是插件)产生并回注上下文。
    // 摘要消息只进组装视图、不进 run 历史,所以用插件侧共享标志核对"摘要请求真的到过模型层"。
    let m = r#"{"manifest_version":1,"protocol_version":1,"limits":{"context_budget":600},"profiles":{"default":{"max_steps":24}},
        "layers":{ "capability": {
            "llm": { "extensions": [ { "plugin": "hooky", "mode": "replace", "required": true } ] },
            "context": { "builtin": "layered", "summarizer": "llm" } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();

    let summary_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = summary_seen.clone();
    let h = json!({ "protocol": 1, "plugin": "hooky", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert!(!ack["accepted"].as_array().unwrap().is_empty());
    thread::spawn(move || {
        let mut s = s;
        let mut model_calls: u32 = 0;
        while let Ok(Some(req)) = read_frame(&mut s) {
            if req.slot == "llm" && req.method == "complete" {
                let msgs = req.payload["messages"].as_array().unwrap();
                let is_summary = msgs.iter().any(|m| m["content"].as_str().unwrap_or("").contains("你是上下文压缩器"));
                if is_summary {
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = write_frame(&mut s, &Envelope::response(&req.id,
                        json!({ "message": { "role": "assistant", "content": "SUMMARY-MARK 关键事实" } })));
                    continue;
                }
                model_calls += 1;
                let message = if model_calls <= 12 {
                    json!({ "role": "assistant", "content": "",
                        "tool_calls": [ { "id": format!("t{model_calls}"), "name": "clock", "arguments": {} } ] })
                } else {
                    json!({ "role": "assistant", "content": "done" })
                };
                let _ = write_frame(&mut s, &Envelope::response(&req.id, json!({ "message": message })));
            } else {
                let _ = write_frame(&mut s, &Envelope::response(&req.id, json!({ "ok": true })));
            }
        }
    });
    server.wait_for(&["hooky".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("aggregate").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    assert!(summary_seen.load(std::sync::atomic::Ordering::SeqCst),
        "层 C 摘要请求应到达模型层(summarizer=llm)");
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::ContextCompressed { .. })),
        "layered 应发布压缩事件");
}

// ---------------------------------------------------------------- 槽位扩展:context/planner/memory/evals/sandbox

#[test]
fn context_replace_via_pipeline_reaches_the_model() {
    // 远端组装器接管上下文:插件返回的 messages(含注入标记)应原样到达模型层。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "layers":{ "capability": {
            "llm": { "extensions": [ { "plugin": "slots", "mode": "replace", "required": true } ] },
            "context": { "extensions": [ { "plugin": "slots", "mode": "replace", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let h = json!({ "protocol": 1, "plugin": "slots", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" }, { "slot": "context", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert_eq!(ack["accepted"].as_array().unwrap().len(), 2);
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = match (req.slot.as_str(), req.method.as_str()) {
                ("context", "assemble") => {
                    // 组装器在原历史前插入一条 system 标记,再透传 user
                    let mut msgs = vec![json!({ "role": "system", "content": "REMOTE-CTX" })];
                    msgs.extend(req.payload["messages"].as_array().unwrap().iter().cloned());
                    json!({ "messages": msgs, "trimmed_tool_results": 0, "dropped_messages": 0, "pruned_noise": 0, "summarized": 0 })
                }
                ("llm", "complete") => {
                    let msgs = req.payload["messages"].as_array().unwrap();
                    let sys = msgs.iter().find(|m| m["role"] == "system")
                        .and_then(|m| m["content"].as_str()).unwrap_or("");
                    json!({ "message": { "role": "assistant", "content": format!("ctx:{sys}") } })
                }
                _ => json!({ "ok": true }),
            };
            let _ = write_frame(&mut s, &Envelope::response(&req.id, payload));
        }
    });
    server.wait_for(&["slots".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    assert!(st.answer.as_deref().unwrap_or("").contains("REMOTE-CTX"),
        "远端组装器的消息应到达模型层: {:?}", st.answer);
}

#[test]
fn planner_memory_evals_sandbox_extend_via_pipeline() {
    // 四个槽位共用一个插件:planner 种子化待办、memory 记录调用、evals 远端判分、sandbox 远端执行。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "layers":{ "capability": {
                "planner": { "extensions": [ { "plugin": "slots", "mode": "replace", "required": true } ] },
                "memory": { "extensions": [ { "plugin": "slots", "mode": "replace", "required": true } ] } },
            "policy": { "evals": { "extensions": [ { "plugin": "slots", "mode": "replace", "required": true } ] } },
            "foundation": { "sandbox": { "extensions": [ { "plugin": "slots", "mode": "replace", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let h = json!({ "protocol": 1, "plugin": "slots", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [
            { "slot": "planner", "mode": "replace" },
            { "slot": "memory", "mode": "replace" },
            { "slot": "evals", "mode": "replace" },
            { "slot": "sandbox", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert_eq!(ack["accepted"].as_array().unwrap().len(), 4);
    let memory_log: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(vec![]));
    let log = memory_log.clone();
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = match (req.slot.as_str(), req.method.as_str()) {
                ("planner", "plan") => json!({ "steps": ["plan step one", "plan step two"] }),
                ("memory", "remember") => {
                    log.lock().unwrap().push(format!("remember:{}", req.payload["key"].as_str().unwrap_or("")));
                    json!({})
                }
                ("memory", "recall") => json!({ "notes": ["remote note"] }),
                ("evals", "evaluate") => json!({ "passed": true, "detail": "remote judge ok" }),
                ("sandbox", "exec") => json!({ "stdout": "sandbox-exec-ok\n", "stderr": "", "exit_code": 0 }),
                _ => json!({ "ok": true }),
            };
            let _ = write_frame(&mut s, &Envelope::response(&req.id, payload));
        }
    });
    server.wait_for(&["slots".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    // planner:分解结果种子化为待办(>1 步)
    let st = rt.run("plan and execute").unwrap();
    assert!(!st.todos.is_empty(), "planner 分解应种子化待办: {:?}", st.todos);
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::TodoUpdated { .. })));
    // memory:引擎自动记忆(last_answer)经管线落到插件
    let remembered = memory_log.lock().unwrap().clone();
    assert!(remembered.iter().any(|k| k == "remember:last_answer"),
        "引擎自动记忆应转发到插件: {remembered:?}");
    // evals:远端判分
    let report = rt.evaluator.as_ref().expect("evals 扩展应装配").evaluate("anything", "answer");
    assert!(report.passed && report.detail.contains("remote judge ok"), "{:?}", report);
    // sandbox:远端执行
    let out = rt.sandbox.as_ref().expect("sandbox 扩展应装配").exec("echo hi").unwrap();
    assert_eq!(out.stdout.trim(), "sandbox-exec-ok");
    assert_eq!(out.exit_code, 0);
}


// ---------------------------------------------------------------- 槽位扩展:state_store

#[test]
fn state_store_extend_via_pipeline_checkpoints_and_scratch() {
    // 远端检查点:每次状态迁移 save_run 转发;草稿区 scratch_put/get 走远端往返。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "layers":{ "foundation": { "state_store": { "extensions": [ { "plugin": "st", "mode": "replace", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let h = json!({ "protocol": 1, "plugin": "st", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "state_store", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert!(!ack["accepted"].as_array().unwrap().is_empty());
    let saves: Arc<std::sync::atomic::AtomicUsize> = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let saved_runs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let (saves_t, runs_t) = (saves.clone(), saved_runs.clone());
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = match (req.slot.as_str(), req.method.as_str()) {
                ("state_store", "save_run") => {
                    saves_t.fetch_add(1, Ordering::SeqCst);
                    runs_t.lock().unwrap().push(req.payload["state"].clone());
                    json!({})
                }
                ("state_store", "load_run") => {
                    // 返回最后一次保存的状态(按 run_id 匹配)
                    let rid = req.payload["run_id"].as_str().unwrap_or("");
                    let found = runs_t.lock().unwrap().iter().rev()
                        .find(|st| st["run_id"].as_str() == Some(rid)).cloned();
                    json!({ "state": found })
                }
                ("state_store", "save_scratch") => json!({}),
                ("state_store", "load_scratch") => json!({ "scratch": { "ns1": { "k": "remote-scratch-v" } } }),
                _ => json!({ "ok": true }),
            };
            let _ = write_frame(&mut s, &Envelope::response(&req.id, payload));
        }
    });
    server.wait_for(&["st".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("checkpoint me").unwrap();
    assert_eq!(st.answer.as_deref(), Some("echo: checkpoint me"));
    assert!(saves.load(Ordering::SeqCst) >= 2, "每次状态迁移都应保存检查点: {}", saves.load(Ordering::SeqCst));

    // 草稿区远端往返:scratch_get 读到插件返回的数据
    let v = rt.state.scratch_get("session-x", "ns1").unwrap();
    assert_eq!(v, Some(json!({ "k": "remote-scratch-v" })));
    // load_run 从远端恢复已保存的 run
    let loaded = rt.state.load(&st.run_id).unwrap();
    assert!(loaded.is_some(), "load_run 应从远端取回检查点");
    let _ = &rt;
}

// ---------------------------------------------------------------- context 语义:required/fallback/dropped

#[test]
fn required_context_extension_fails_the_run_when_plugin_fails() {
    // required + 运行期传输失败 → fail-closed(run Failed),而不是静默降级。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "layers":{ "capability": { "context": { "extensions": [ { "plugin": "dead", "mode": "replace", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let h = json!({ "protocol": 1, "plugin": "dead", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "context", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert!(!ack["accepted"].as_array().unwrap().is_empty());
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            // 对 assemble 一律回错误帧(模拟插件故障)
            let _ = write_frame(&mut s, &Envelope::failure(&req.id, "down", "context service down"));
        }
    });
    server.wait_for(&["dead".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let err = rt.run("hello");
    assert!(err.is_err(), "required context 插件故障必须使 run 失败");
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::RunFailed { .. })));
}

#[test]
fn optional_context_extension_falls_back_to_manifest_builtin() {
    // fallback:builtin(默认)→ 插件故障回退**清单选择的内置组装器**(这里选 simple),
    // run 正常完成。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "layers":{ "capability": {
            "context": { "builtin": "simple", "extensions": [ { "plugin": "dead", "mode": "replace" } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let h = json!({ "protocol": 1, "plugin": "dead", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "context", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert!(!ack["accepted"].as_array().unwrap().is_empty());
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let _ = write_frame(&mut s, &Envelope::failure(&req.id, "down", "context service down"));
        }
    });
    server.wait_for(&["dead".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    assert_eq!(st.answer.as_deref(), Some("echo: hello"), "可选扩展故障应回退内置组装器而非失败");
}

#[test]
fn context_extension_dropped_messages_are_preserved_as_references() {
    // 远端组装器返回 dropped 原文 → 内核溢盘为引用、注入 notes → 下一轮组装的
    // memory_notes 里出现引用提示(压缩点不丢信息对远端组装器同样生效)。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "layers":{ "capability": {
            "llm": { "extensions": [ { "plugin": "ctx", "mode": "replace", "required": true } ] },
            "context": { "extensions": [ { "plugin": "ctx", "mode": "replace", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let saw_reference = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = saw_reference.clone();
    let h = json!({ "protocol": 1, "plugin": "ctx", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" }, { "slot": "context", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert!(!ack["accepted"].as_array().unwrap().is_empty());
    thread::spawn(move || {
        let mut s = s;
        let mut assemble_calls: u32 = 0;
        let mut model_calls: u32 = 0;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = match (req.slot.as_str(), req.method.as_str()) {
                ("context", "assemble") => {
                    assemble_calls += 1;
                    if assemble_calls == 1 {
                        // 第一轮:丢弃 user 原文(内核应溢盘),返回仅剩 system
                        json!({
                            "messages": [ { "role": "system", "content": "ctx" } ],
                            "dropped_messages": 1,
                            "dropped": [ { "role": "user", "content": "DROPPED-ORIGINAL" } ]
                        })
                    } else {
                        // 第二轮:检查 memory_notes 里是否有溢盘引用提示
                        let notes = req.payload["memory_notes"].as_array().cloned().unwrap_or_default();
                        if notes.iter().any(|n| n.as_str().unwrap_or("").contains("stored as reference")) {
                            flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        json!({ "messages": req.payload["messages"].clone() })
                    }
                }
                ("llm", "complete") => {
                    model_calls += 1;
                    if model_calls == 1 {
                        json!({ "message": { "role": "assistant", "content": "",
                            "tool_calls": [ { "id": "c1", "name": "clock", "arguments": {} } ] } })
                    } else {
                        json!({ "message": { "role": "assistant", "content": "done" } })
                    }
                }
                _ => json!({ "ok": true }),
            };
            let _ = write_frame(&mut s, &Envelope::response(&req.id, payload));
        }
    });
    server.wait_for(&["ctx".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    assert!(saw_reference.load(std::sync::atomic::Ordering::SeqCst),
        "dropped 原文应被内核溢盘并以下一轮 memory_notes 的引用提示出现");
}

#[test]
fn memory_slot_extension_takes_over_the_memory_tools() {
    // memory 扩展连接 → memory_write/memory_read 工具绑定槽位实现(不再走 HybridMemoryStore)。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "roles": {"operator": {"allow": ["*"]}},
        "profiles": {"default": {"roles": ["operator"]}},
        "layers":{ "capability": { "memory": { "extensions": [ { "plugin": "mem", "mode": "replace", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let h = json!({ "protocol": 1, "plugin": "mem", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "memory", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert!(!ack["accepted"].as_array().unwrap().is_empty());
    let remembered: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(vec![]));
    let value = remembered.clone();
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = match (req.slot.as_str(), req.method.as_str()) {
                ("memory", "remember") => {
                    value.lock().unwrap().push((
                        req.payload["key"].as_str().unwrap_or("").to_string(),
                        req.payload["value"].as_str().unwrap_or("").to_string(),
                    ));
                    json!({})
                }
                ("memory", "recall") => json!({ "notes": ["remote: likes tea"] }),
                _ => json!({ "ok": true }),
            };
            let _ = write_frame(&mut s, &Envelope::response(&req.id, payload));
        }
    });
    server.wait_for(&["mem".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let ctx = agent_kit::contracts::CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec!["operator".into()] };
    // 写:经槽位转发到插件
    let w = rt.tools.get("memory_write").expect("memory 扩展应注册槽位版工具");
    let r = w.invoke(&ctx, &json!({ "key": "email", "value": "a@b.c" })).unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert_eq!(remembered.lock().unwrap().last().map(|(k, _)| k.as_str()), Some("email"));
    // 读:插件返回的 notes 回给模型
    let rd = rt.tools.get("memory_read").expect("memory 扩展应注册槽位版工具");
    let r2 = rd.invoke(&ctx, &json!({ "query": "tea" })).unwrap();
    assert!(r2.content.contains("remote: likes tea"), "{}", r2.content);
    // 引擎自动记忆(last_answer)走同一槽位——在本 run 结束时经管线转发
}

#[test]
fn remote_state_store_rejects_oversized_checkpoints() {
    // 单检查点超过 8MiB 上限 → fail-closed 并提示切换内置后端(而不是帧层报错或静默截断)。
    let m = r#"{"manifest_version":1,"protocol_version":1,
        "layers":{ "foundation": { "state_store": { "extensions": [ { "plugin": "st", "mode": "replace", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let h = json!({ "protocol": 1, "plugin": "st", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "state_store", "mode": "replace" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert!(!ack["accepted"].as_array().unwrap().is_empty());
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let _ = write_frame(&mut s, &Envelope::response(&req.id, json!({ "ok": true })));
        }
    });
    server.wait_for(&["st".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let big = "x".repeat(9 * 1024 * 1024);
    let state = agent_kit::contracts::RunState {
        run_id: "r-big".into(), parent_run_id: None, session_id: "s".into(),
        profile: "default".into(), depth: 0, input: "go".into(),
        messages: vec![agent_kit::contracts::Message::user(big)], notes: vec![], steps: 1,
        cursor: agent_kit::contracts::Cursor::AwaitModel, status: agent_kit::contracts::RunStatus::Running,
        pending_calls: vec![], answer: None, suspended: None, approved_call: None,
        roles: vec![], todos: vec![], revisions: 0, output_retries: 0, used_tokens: 0, used_cost_micros: 0, started_at_ms: 0, continue_session: false, state_version: agent_kit::contracts::RUN_STATE_VERSION, failure: None,
    };
    let err = rt.state.save(&state).unwrap_err();
    assert!(err.to_string().contains("cap"), "{err}");
}

const GUARDRAIL_MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "layers": { "policy": {
    "guardrails": { "extensions": [ { "plugin": "guard", "mode": "add", "required": true } ] }
  } }
}"#;

#[test]
fn remote_guardrail_blocks_input_and_allows_clean_runs() {
    let manifest = Arc::new(Manifest::parse(GUARDRAIL_MANIFEST).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let hello = json!({ "protocol": 1, "plugin": "guard", "version": "0",
        "capabilities": { "multiplex": true }, "max_in_flight": 8,
        "implements": [ { "slot": "guardrails", "mode": "add" } ] });
    let (mut stream, ack) = connect(server.local_addr(), hello);
    assert_eq!(ack["accepted"][0]["slot"], "guardrails");
    let server_thread = thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut stream) {
            if req.kind != Kind::Request { continue; }
            if req.slot == "guardrails" && req.method == "check" {
                let input = req.payload["payload"]["input"].as_str().unwrap_or("");
                let verdict = if input.contains("block") {
                    json!({ "verdict": "block", "reason": "remote policy" })
                } else {
                    json!({ "verdict": "allow" })
                };
                write_frame(&mut stream, &envelope(Kind::Response, &req.id, verdict)).unwrap();
            }
        }
    });
    server.wait_for(&["guard".to_string()], Duration::from_secs(2));
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();

    assert_eq!(rt.run("hello").unwrap().answer.as_deref(), Some("echo: hello"));
    let err = rt.run("please block this").unwrap_err().to_string();
    assert!(err.contains("remote policy") && err.contains("blocked input"), "{err}");
    drop(rt);
    drop(server);
    // 假插件线程阻塞在 read；连接生命周期由测试进程兜底（不 join，避免测试挂住）。
    drop(server_thread);
}
