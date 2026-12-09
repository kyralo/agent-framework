//! 回归基准：给已落地的优化配上可重复的数字。
//!
//! 运行：`cargo test --release --test bench -- --ignored --nocapture`
//! 默认 #[ignore]，不进常规测试；数字退化时应在此处回归可见。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_kit::contracts::Event;
use agent_kit::defaults::CliFrontend;
use agent_kit::engine::events::EventBus;
use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use agent_kit::runtime::Runtime;
use serde_json::{json, Value};

mod common;
use common::{call, Script};

// ---------------------------------------------------------------- 基线：管线往返

#[test]
#[ignore]
fn bench_pipeline_roundtrip() {
    let (manifest, server, addr) = start_bench();
    let (stream, _) = connect_plugin(addr, hello_bench(false));
    thread::spawn(move || serve_echo(stream));
    server.wait_for(&["bench".to_string()], Duration::from_secs(2));
    let _rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let conn = server.plugin("bench").unwrap();

    let mut samples = vec![];
    for _ in 0..200 {
        let t = Instant::now();
        conn.call("llm", "complete", "t", json!({"q": 1})).unwrap();
        samples.push(t.elapsed().as_micros() as f64);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| samples[(q * (samples.len() - 1) as f64) as usize];
    println!("[bench] 管线往返 100B×200：p50={:.1}µs p99={:.1}µs", p(0.5), p(0.99));
}

// ---------------------------------------------------------------- 控制面：64 并发 run（内核侧）

#[test]
#[ignore]
fn bench_control_concurrency_64() {
    const N: usize = 64;
    let (_manifest, server, addr) = start_bench();
    let (stream, _) = connect_plugin(addr, hello_bench(false));
    thread::spawn(move || serve_bench_llm(stream));
    server.wait_for(&["bench".to_string()], Duration::from_secs(2));

    let mut control = std::net::TcpStream::connect(addr).unwrap();
    control.set_nodelay(true).unwrap();
    let control_hello = Envelope {
        kind: Kind::Hello,
        ..Envelope::request("h-control", "", "", "", json!({
            "protocol": 1, "role": "control", "session_id": "bench-c64"
        }))
    };
    write_frame(&mut control, &control_hello).unwrap();
    let ack = read_frame(&mut control).unwrap().unwrap();
    assert!(ack.payload.get("error").is_none(), "{:?}", ack.payload);

    let t0 = Instant::now();
    for i in 0..N {
        let req = Envelope::request(
            &format!("c{i}"), "agent", "run", "", json!({ "input": format!("task-{i}") }),
        );
        write_frame(&mut control, &req).unwrap();
    }
    let mut done = 0;
    while done < N {
        let env = read_frame(&mut control).unwrap().unwrap();
        if env.kind == Kind::Event {
            continue;
        }
        assert_eq!(env.kind, Kind::Response);
        assert!(env.error.is_none(), "{:?}", env.error);
        assert_eq!(env.payload["status"], "finished");
        done += 1;
    }
    let dt = t0.elapsed();
    println!(
        "[bench] 单控制连接 64 并发 run（内核侧，无 SDK 开销）：{:?}，{:.0} req/s",
        dt,
        N as f64 / dt.as_secs_f64()
    );
}

// ---------------------------------------------------------------- 线上字节：增量历史开/关

fn bench_wire_bytes(incremental: bool) -> u64 {
    const STEPS: usize = 10;
    let _tool_result = "x".repeat(2000);

    let (manifest, server, addr) = start_bench();
    let (stream, _) = connect_plugin(addr, hello_bench(incremental));
    let bytes = Arc::new(AtomicUsize::new(0));
    let bytes2 = bytes.clone();
    let cache: Arc<Mutex<std::collections::HashMap<String, Vec<Value>>>> = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let cache2 = cache.clone();
    thread::spawn(move || {
        let mut s = stream;
        let tool_result = "x".repeat(2000);
        while let Ok(Some(frame)) = read_frame(&mut s) {
            if frame.kind != Kind::Request {
                continue;
            }
            let reply = match frame.slot.as_str() {
                "llm" => {
                    bytes2.fetch_add(serde_json::to_vec(&frame).map(|v| v.len()).unwrap_or(0), Ordering::SeqCst);
                    let base = &frame.payload["history_base"];
                    let msgs = frame.payload["messages"].as_array().cloned().unwrap_or_default();
                    let defining = base.is_object() && base["defining"].as_bool().unwrap_or(false);
                    let mut full = msgs.clone();
                    let mut bid = String::new();
                    if base.is_object() {
                        bid = base["id"].as_str().unwrap_or("").to_string();
                        let count = base["count"].as_u64().unwrap_or(0) as usize;
                        if !defining {
                            let cache = cache2.lock().unwrap();
                            if let Some(c) = cache.get(&bid).filter(|c| c.len() == count) {
                                full = [c.clone(), msgs.clone()].concat();
                            }
                        }
                    }
                    *cache2.lock().unwrap().entry(bid).or_default() = full.clone();
                    let tool_steps = full.iter().filter(|m| m["role"] == "tool").count();
                    let message = if tool_steps < STEPS {
                        json!({ "role": "assistant", "content": "", "tool_calls": [
                            { "id": format!("t{tool_steps}"), "name": "pad", "arguments": {} } ] })
                    } else {
                        json!({ "role": "assistant", "content": "final" })
                    };
                    Envelope::response(&frame.id, json!({ "message": message }))
                }
                _ => Envelope::response(&frame.id, json!({ "content": tool_result, "is_error": false })),
            };
            write_frame(&mut s, &reply).unwrap();
        }
    });
    server.wait_for(&["bench".to_string()], Duration::from_secs(2));
    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("bench").unwrap();
    assert_eq!(st.answer.as_deref(), Some("final"));
    bytes.load(Ordering::SeqCst) as u64
}

#[test]
#[ignore]
fn bench_incremental_history_wire_bytes() {
    let off = bench_wire_bytes(false);
    let on = bench_wire_bytes(true);
    println!(
        "[bench] {steps} 步 × 2KB 工具结果的 llm 请求线上字节：全量={off}B 增量={on}B（{pct:.1}%）",
        steps = 10,
        pct = on as f64 / off as f64 * 100.0
    );
}

// ---------------------------------------------------------------- 上下文：溢盘开/关

#[test]
#[ignore]
fn bench_result_spill_context_size() {
    use agent_kit::contracts::Message as M;
    struct BigTool;
    impl agent_kit::contracts::Tool for BigTool {
        fn spec(&self) -> agent_kit::contracts::ToolSpec {
            agent_kit::contracts::ToolSpec {
                name: "big".into(),
                description: String::new(),
                parameters: json!({"type":"object"}),
                side_effect: agent_kit::contracts::SideEffect::Read,
                timeout_ms: 10_000,
            }
        }
        fn invoke(&self, _c: &agent_kit::contracts::CallCtx, _a: &Value) -> agent_kit::error::Result<agent_kit::contracts::ToolResult> {
            Ok(agent_kit::contracts::ToolResult::ok("y".repeat(200_000)))
        }
    }
    for (label, limit) in [("关闭", "0"), ("开启(64KiB)", "65536")] {
        let mut rt = Runtime::build(
            &Manifest::parse(&format!(r#"{{"manifest_version":1,"protocol_version":1,"limits":{{"result_ref_bytes":{limit},"context_budget":0}}}}"#)).unwrap(),
            None,
            Arc::new(CliFrontend),
        )
        .unwrap();
        rt.tools.register(Arc::new(BigTool)).unwrap();
        let script = Script::new(vec![
            M::assistant_tool_calls(vec![call("b1", "big", json!({}))]),
            M::assistant("done"),
        ]);
        rt.llm = script.clone();
        rt.run("go").unwrap();
        let chars: usize = script.seen.lock().unwrap()[1].messages.iter().map(|m| m.content.len()).sum();
        println!("[bench] 200KB 工具结果后第二次模型调用的上下文：溢盘{label} = {chars} 字符");
    }
}

// ---------------------------------------------------------------- 压缩触发率

#[test]
#[ignore]
fn bench_context_compression_rate() {
    struct LongRead;
    impl agent_kit::contracts::Tool for LongRead {
        fn spec(&self) -> agent_kit::contracts::ToolSpec {
            agent_kit::contracts::ToolSpec {
                name: "read".into(), description: String::new(), parameters: json!({"type":"object"}),
                side_effect: agent_kit::contracts::SideEffect::Read, timeout_ms: 10_000,
            }
        }
        fn invoke(&self, _c: &agent_kit::contracts::CallCtx, _a: &Value) -> agent_kit::error::Result<agent_kit::contracts::ToolResult> {
            Ok(agent_kit::contracts::ToolResult::ok("z".repeat(300)))
        }
    }
    let mut rt = Runtime::build(
        &Manifest::parse(r#"{"manifest_version":1,"protocol_version":1,"limits":{"context_budget":400}}"#).unwrap(),
        None,
        Arc::new(CliFrontend),
    )
    .unwrap();
    rt.tools.register(Arc::new(LongRead)).unwrap();
    let msgs: Vec<agent_kit::contracts::Message> = (0..6)
        .map(|i| agent_kit::contracts::Message::assistant_tool_calls(vec![call(&format!("c{i}"), "read", json!({}))]))
        .chain(std::iter::once(agent_kit::contracts::Message::assistant("done")))
        .collect();
    rt.llm = Script::new(msgs);
    rt.run("go").unwrap();
    let compressed = rt.bus.history().iter().filter(|e| matches!(e, Event::ContextCompressed { .. })).count();
    println!("[bench] 预算 400 字符 × 6 步长链路：ContextCompressed 事件 {compressed} 次");
}

// ---------------------------------------------------------------- 事件总线：慢订阅者

#[test]
#[ignore]
fn bench_event_bus_overflow() {
    let bus = EventBus::new();
    use agent_kit::contracts::EventSource;
    bus.subscribe(Box::new(|_| std::thread::sleep(Duration::from_millis(2))));
    thread::sleep(Duration::from_millis(50));
    let t = Instant::now();
    for i in 0..5000 {
        bus.publish(Event::RunFinished { run_id: format!("r{i}"), answer: String::new() });
    }
    let dt = t.elapsed();
    println!("[bench] 5000 事件发布（2ms 慢订阅者在场）：{dt:?}，满队丢弃 {}", bus.dropped_count());
}

// ---------------------------------------------------------------- 公共

const BENCH_MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "limits": { "total_steps": 32 },
  "profiles": { "default": { "max_steps": 16 } },
  "layers": { "capability": {
    "llm":   { "extensions": [ { "plugin": "bench", "mode": "replace" } ] },
    "tools": { "extensions": [ { "plugin": "bench", "mode": "add" } ] }
  } }
}"#;

fn start_bench() -> (Arc<Manifest>, PipelineServer, SocketAddr) {
    let manifest = Arc::new(Manifest::parse(BENCH_MANIFEST).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    let addr = server.local_addr();
    (manifest, server, addr)
}

fn hello_bench(incremental: bool) -> Value {
    json!({ "protocol": 1, "plugin": "bench", "version": "0",
        "capabilities": { "multiplex": true, "incremental_history": incremental },
        "max_in_flight": 128,
        "implements": [
          { "slot": "llm", "mode": "replace" },
          { "slot": "tools", "mode": "add",
            "tools": [ { "name": "pad", "parameters": { "type": "object" } } ] } ] })
}

fn connect_plugin(addr: SocketAddr, hello: Value) -> (std::net::TcpStream, Value) {
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    let env = Envelope { v: 1, id: "h1".into(), kind: Kind::Hello, slot: String::new(), method: String::new(), trace_id: String::new(), payload: hello, error: None, deadline_ms: None, seq: None };
    write_frame(&mut s, &env).unwrap();
    let ack = read_frame(&mut s).unwrap().unwrap();
    (s, ack.payload)
}

fn serve_echo(mut s: std::net::TcpStream) {
    while let Ok(Some(req)) = read_frame(&mut s) {
        let payload = json!({ "message": { "role": "assistant", "content": "ok" } });
        let _ = write_frame(&mut s, &Envelope::response(&req.id, payload));
    }
}

/// 64 并发 run 用的最小模型层：每个请求独立线程 + 1ms 延迟后回 "ok"。
/// 串行回复会让 64 个 run 在插件侧排队，测不出控制面并发。
fn serve_bench_llm(s: std::net::TcpStream) {
    let mut reader = s.try_clone().unwrap();
    let writer = Arc::new(Mutex::new(s));
    while let Ok(Some(req)) = read_frame(&mut reader) {
        if req.kind != Kind::Request {
            continue;
        }
        let writer = writer.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(1));
            let payload = json!({ "message": { "role": "assistant", "content": "ok" } });
            if let Ok(mut out) = writer.lock() {
                let _ = write_frame(&mut *out, &Envelope::response(&req.id, payload));
            }
        });
    }
}
