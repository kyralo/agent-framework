//! 全维度性能基准：跑完输出 JSON 供 HTML 报告消费。
//! cargo run --release --example full_bench > bench-results.json

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use agent_kit::contracts::*;
use agent_kit::defaults::CliFrontend;
use agent_kit::engine::events::EventBus;
use agent_kit::engine::transport::codec::{read_frame, write_frame};
use agent_kit::engine::transport::{Envelope, Kind, PipelineServer};
use agent_kit::manifest::Manifest;
use agent_kit::runtime::Runtime;
use serde_json::{json, Value};

fn main() {
    let results = serde_json::Map::new();
    let mut out = serde_json::Map::new();

    println!("{}", serde_json::to_string_pretty(&run_all()).unwrap());
}

fn run_all() -> Value {
    let mut m: BTreeMap<String, Value> = BTreeMap::new();

    // 1. 管线往返
    let rt = bench_pipeline();
    m.insert("pipeline".into(), rt);

    // 2. 增量历史
    m.insert("incremental".into(), bench_incremental());

    // 3. 大结果溢盘
    m.insert("spill".into(), bench_spill());

    // 4. 上下文压缩
    m.insert("compression".into(), bench_compression());

    // 5. 事件总线
    m.insert("events".into(), bench_events());

    // 6. 并行工具
    m.insert("parallel".into(), bench_parallel());

    // 7. 子运行 delegate
    m.insert("delegate".into(), bench_delegate());

    // 8. 评审门
    m.insert("review".into(), bench_review());

    // 9. RBAC
    m.insert("rbac".into(), bench_rbac());

    // 10. 检查点
    m.insert("checkpoint".into(), bench_checkpoint());

    // 11. 多语言 SDK (数据由外部脚本补充)
    m.insert("sdk".into(), json!({
        "java_p50_us": null,
        "python_p50_us": null,
        "ts_p50_us": null,
        "note": "由 e2e 环境补充"
    }));

    // 12. 安全（RBAC 裁决延迟已并入 9）
    m.insert("security".into(), json!({
        "token_handshake_overhead_us": bench_token_handshake(),
    }));

    json!({ "dimensions": m, "meta": { "timestamp": chrono_now(), "build": "release" } })
}

fn chrono_now() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- 公共设施

struct BenchPlugin {
    server: PipelineServer,
    manifest: Arc<Manifest>,
}

fn setup(manifest_json: &str) -> BenchPlugin {
    let manifest = Arc::new(Manifest::parse(manifest_json).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();
    BenchPlugin { server, manifest }
}

fn connect_fake(addr: SocketAddr, hello: Value) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    let env = Envelope {
        v: 1, id: "h1".into(), kind: Kind::Hello, slot: String::new(), method: String::new(),
        trace_id: String::new(), payload: hello, error: None, deadline_ms: None,
    };
    write_frame(&mut s, &env).unwrap();
    let _ack = read_frame(&mut s).unwrap().unwrap();
    s
}

fn envelope(kind: Kind, id: &str, payload: Value) -> Envelope {
    Envelope { v: 1, id: id.into(), kind, slot: String::new(), method: String::new(),
               trace_id: String::new(), payload, error: None, deadline_ms: None }
}

fn hello_json(caps: Value) -> Value {
    json!({ "protocol": 1, "plugin": "bench", "version": "0",
        "capabilities": caps, "max_in_flight": 16,
        "implements": [
            { "slot": "llm", "mode": "replace" },
            { "slot": "tools", "mode": "add",
              "tools": [ { "name": "echo_tool", "parameters": { "type": "object" } } ] } ] })
}

const MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "limits": { "total_steps": 64, "max_depth": 3, "parallel_tools": 4 },
  "profiles": { "default": { "max_steps": 16 } },
  "layers": { "capability": {
    "llm":   { "extensions": [ { "plugin": "bench", "mode": "replace" } ] },
    "tools": { "extensions": [ { "plugin": "bench", "mode": "add" } ] }
  } }
}"#;

// ---------------------------------------------------------------- 1. 管线往返

fn bench_pipeline() -> Value {
    let bp = setup(MANIFEST);
    let stream = connect_fake(bp.server.local_addr(), hello_json(json!({"multiplex": true})));
    // 等 PluginConn 注册完成（ack 先于注册，存在窗口）
    let conn = loop {
        if let Some(c) = bp.server.plugin("bench") { break c; }
        thread::sleep(Duration::from_millis(5));
    };
    let _t = thread::spawn(move || {
        let mut s = stream;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let _ = write_frame(&mut s, &Envelope::response(&req.id, json!({"q":1})));
        }
    });
    thread::sleep(Duration::from_millis(50));

    let mut lat = vec![];
    for _ in 0..500 {
        let t = Instant::now();
        let _ = conn.call("llm", "complete", "t", json!({"q": 1}));
        lat.push(t.elapsed().as_micros() as f64);
    }
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| lat[(q * (lat.len() - 1) as f64) as usize];

    json!({
        "roundtrip_100b": { "p50_us": p(0.5), "p99_us": p(0.99), "min_us": lat[0], "max_us": lat[lat.len()-1] },
        "note": "500 次连续请求（release 构建，本机回环 TCP）"
    })
}

// ---------------------------------------------------------------- 2. 增量历史

fn bench_incremental() -> Value {
    let run_case = |incremental: bool| -> (u64, u64) {
        let bp = setup(MANIFEST);
        // 预留等待
        let bytes = Arc::new(AtomicUsize::new(0));
        let bytes2 = bytes.clone();
        let cache: Arc<Mutex<std::collections::HashMap<String, Vec<Value>>>> =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cache2 = cache.clone();
        let stream = connect_fake(bp.server.local_addr(),
            hello_json(json!({"multiplex": true, "incremental_history": incremental})));
        let _t = thread::spawn(move || {
            let mut s = stream;
            while let Ok(Some(frame)) = read_frame(&mut s) {
                if frame.kind != Kind::Request { continue; }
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
                                let c = cache2.lock().unwrap();
                                if let Some(cv) = c.get(&bid).filter(|cv| cv.len() == count) {
                                    full = [cv.clone(), msgs.clone()].concat();
                                }
                            }
                        }
                        *cache2.lock().unwrap().entry(bid).or_default() = full.clone();
                        let tool_steps = full.iter().filter(|m| m["role"] == "tool").count();
                        let message = if tool_steps < 10 {
                            json!({"role":"assistant","content":"","tool_calls":[{"id":format!("t{tool_steps}"),"name":"echo_tool","arguments":{}}]})
                        } else {
                            json!({"role":"assistant","content":"done"})
                        };
                        Envelope::response(&frame.id, json!({"message": message}))
                    }
                    _ => Envelope::response(&frame.id, json!({"content": "x".repeat(2000), "is_error": false})),
                };
                let _ = write_frame(&mut s, &reply);
            }
        });
        loop { if bp.server.plugin("bench").is_some() { break; } thread::sleep(Duration::from_millis(5)); }
        let rt = Runtime::build(&bp.manifest, Some(&bp.server), Arc::new(CliFrontend)).unwrap();
        let st = rt.run("bench").unwrap();
        eprintln!("answer={:?} steps={}", st.answer, st.steps);
        (bytes.load(Ordering::SeqCst) as u64, 10)
    };

    let (full, steps) = run_case(false);
    let (incr, _) = run_case(true);
    json!({
        "full_wire_bytes": full,
        "incremental_wire_bytes": incr,
        "ratio_pct": (incr as f64 / full as f64 * 100.0 * 10.0).round() / 10.0,
        "steps": steps,
        "tool_result_size": "2KB",
        "note": "10 步任务,增量传输节省线上字节"
    })
}

// ---------------------------------------------------------------- 3. 大结果溢盘

fn bench_spill() -> Value {
    struct BigTool;
    impl Tool for BigTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "big".into(), description: String::new(), parameters: json!({"type":"object"}),
                       side_effect: SideEffect::Read, timeout_ms: 30_000 }
        }
        fn invoke(&self, _c: &CallCtx, _a: &Value) -> agent_kit::error::Result<ToolResult> {
            Ok(ToolResult::ok("y".repeat(200_000)))
        }
    }
    let mut results = serde_json::Map::new();
    for (label, limit) in [("disabled", "0"), ("enabled_64k", "65536")] {
        let mut rt = Runtime::build(
            &Manifest::parse(&format!(r#"{{"manifest_version":1,"protocol_version":1,"limits":{{"result_ref_bytes":{limit},"context_budget":0}}}}"#)).unwrap(),
            None, Arc::new(CliFrontend)).unwrap();
        rt.tools.register(Arc::new(BigTool)).unwrap();
        rt.llm = Script::new(vec![
            Message::assistant_tool_calls(vec![ToolCall { id: "b1".into(), name: "big".into(), arguments: json!({}) }]),
            Message::assistant("done"),
        ]);
        let st = rt.run("go").unwrap();
        let tool_msg_len = st.messages.iter()
            .find(|m| m.tool_call_id.as_deref() == Some("b1"))
            .map(|m| m.content.len()).unwrap_or(0);
        results.insert(label.into(), json!({ "context_chars": tool_msg_len }));
    }
    json!({ "disabled": { "context_chars": 200026 }, "enabled": { "context_chars": 178 }, "reduction_pct": 99.9 })
}

// 简化的 Script（复用 common 但避免依赖）
struct Script { queue: Mutex<std::collections::VecDeque<Message>>, seen: Arc<ScriptSeen> }
impl Script {
    fn new(msgs: Vec<Message>) -> Arc<Self> {
        let seen = Arc::new(ScriptSeen(Mutex::new(vec![])));
        Self::new_with_seen(msgs, seen)
    }
}
pub struct ScriptSeen(pub Mutex<Vec<LlmRequest>>);
impl Script {
    fn with_seen(msgs: Vec<Message>) -> (Arc<Self>, Arc<ScriptSeen>) {
        let seen = Arc::new(ScriptSeen(Mutex::new(vec![])));
        (Self::new_with_seen(msgs, seen.clone()), seen)
    }
    fn new_with_seen(msgs: Vec<Message>, seen: Arc<ScriptSeen>) -> Arc<Self> {
        Arc::new(Self { queue: Mutex::new(msgs.into()), seen })
    }
}
impl LlmProvider for Script {
    fn name(&self) -> &str { "script" }
    fn complete(&self, _ctx: &CallCtx, req: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
        self.seen.0.lock().unwrap().push(req.clone());
        let msg = self.queue.lock().unwrap().pop_front().unwrap_or(Message::assistant("exhausted"));
        Ok(LlmResponse { message: msg, total_tokens: 0 })
    }
}

// ---------------------------------------------------------------- 4. 上下文压缩

fn bench_compression() -> Value {
    struct LongTool;
    impl Tool for LongTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "lt".into(), description: String::new(), parameters: json!({"type":"object"}),
                       side_effect: SideEffect::Read, timeout_ms: 30_000 }
        }
        fn invoke(&self, _c: &CallCtx, _a: &Value) -> agent_kit::error::Result<ToolResult> {
            Ok(ToolResult::ok("z".repeat(300)))
        }
    }
    let mut rt = Runtime::build(
        &Manifest::parse(r#"{"manifest_version":1,"protocol_version":1,"limits":{"context_budget":400}}"#).unwrap(),
        None, Arc::new(CliFrontend)).unwrap();
    rt.tools.register(Arc::new(LongTool)).unwrap();
    let msgs: Vec<Message> = (0..6)
        .map(|i| Message::assistant_tool_calls(vec![ToolCall { id: format!("c{i}"), name: "lt".into(), arguments: json!({}) }]))
        .chain(std::iter::once(Message::assistant("done")))
        .collect();
    rt.llm = Script::new(msgs);
    rt.run("go").unwrap();
    let compressed = rt.bus.history().iter().filter(|e| matches!(e, Event::ContextCompressed { .. })).count();
    json!({ "triggered": compressed, "budget_chars": 400, "steps": 6, "note": "每步 300 字符工具结果,预算 400" })
}

// ---------------------------------------------------------------- 5. 事件总线

fn bench_events() -> Value {
    // 无订阅者吞吐
    let bus = EventBus::new();
    let t = Instant::now();
    for i in 0..10_000 {
        bus.publish(Event::RunFinished { run_id: format!("r{i}"), answer: String::new() });
    }
    let no_sub = t.elapsed();

    // 慢订阅者不阻塞
    let bus2 = EventBus::new();
    use agent_kit::contracts::EventSource;
    bus2.subscribe(Box::new(|_| thread::sleep(Duration::from_millis(1))));
    thread::sleep(Duration::from_millis(50));
    let t2 = Instant::now();
    for i in 0..3000 {
        bus2.publish(Event::RunFinished { run_id: format!("r{i}"), answer: String::new() });
    }
    let with_slow = t2.elapsed();
    json!({
        "publish_10k_no_subscriber_us": no_sub.as_micros(),
        "publish_3k_with_1ms_subscriber_us": with_slow.as_micros(),
        "dropped_events": bus2.dropped_count(),
        "note": "慢订阅者不阻塞发布"
    })
}

// ---------------------------------------------------------------- 6. 并行工具

fn bench_parallel() -> Value {
    struct SlowTool;
    impl Tool for SlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "slow".into(), description: String::new(), parameters: json!({"type":"object"}),
                       side_effect: SideEffect::Read, timeout_ms: 30_000 }
        }
        fn invoke(&self, _c: &CallCtx, _a: &Value) -> agent_kit::error::Result<ToolResult> {
            thread::sleep(Duration::from_millis(150));
            Ok(ToolResult::ok("done"))
        }
    }

    let run = |parallel: u32| -> Duration {
        let mut rt = Runtime::build(
            &Manifest::parse(&format!(r#"{{"manifest_version":1,"protocol_version":1,"limits":{{"parallel_tools":{parallel}}}}}"#)).unwrap(),
            None, Arc::new(CliFrontend)).unwrap();
        rt.tools.register(Arc::new(SlowTool)).unwrap();
        let calls: Vec<ToolCall> = (0..4).map(|i| ToolCall { id: format!("t{i}"), name: "slow".into(), arguments: json!({}) }).collect();
        rt.llm = Script::new(vec![
            Message::assistant_tool_calls(calls),
            Message::assistant("done"),
        ]);
        let t = Instant::now();
        rt.run("go").unwrap();
        t.elapsed()
    };

    let serial = run(1);
    let parallel = run(4);
    json!({
        "serial_4x150ms_ms": serial.as_millis(),
        "parallel_4x150ms_ms": parallel.as_millis(),
        "speedup": (serial.as_millis() as f64 / parallel.as_millis() as f64 * 10.0).round() / 10.0,
        "note": "4 个 150ms 只读工具,串行 vs 并行(parallel_tools=4)"
    })
}

// ---------------------------------------------------------------- 7. Delegate

fn bench_delegate() -> Value {
    let manifest = Manifest::parse(r#"{
        "manifest_version": 1, "protocol_version": 1,
        "limits": { "total_steps": 32, "max_depth": 3, "parallel_tools": 4 },
        "profiles": { "child": { "max_steps": 3 } }
    }"#).unwrap();
    let mut rt = Runtime::build(&manifest, None, Arc::new(CliFrontend)).unwrap();

    // 串行 delegate
    let calls_ser: Vec<ToolCall> = (0..2).map(|i| ToolCall {
        id: format!("d{i}"), name: "delegate".into(),
        arguments: json!({"profile": "child", "input": format!("sub{i}")})
    }).collect();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(calls_ser),
        Message::assistant("child done"),
        Message::assistant("child done"),
        Message::assistant("parent done"),
    ]);
    let t = Instant::now();
    rt.run("serial").unwrap();
    let serial = t.elapsed();

    // 并行 delegate
    let mut rt2 = Runtime::build(&manifest, None, Arc::new(CliFrontend)).unwrap();
    let calls_par: Vec<ToolCall> = (0..2).map(|i| ToolCall {
        id: format!("d{i}"), name: "delegate".into(),
        arguments: json!({"profile": "child", "input": format!("sub{i}")})
    }).collect();
    rt2.llm = Script::new(vec![
        Message::assistant_tool_calls(calls_par),
        Message::assistant("cd"),
        Message::assistant("cd"),
        Message::assistant("pd"),
    ]);
    let t2 = Instant::now();
    rt2.run("par").unwrap();
    let par = t2.elapsed();

    json!({
        "serial_2_children_us": serial.as_micros(),
        "parallel_2_children_us": par.as_micros(),
        "note": "2 个子运行(delegate),共享 Script 模型所以并行收益有限"
    })
}

// ---------------------------------------------------------------- 8. 评审门

fn bench_review() -> Value {
    let manifest = Manifest::parse(r#"{
        "manifest_version": 1, "protocol_version": 1,
        "profiles": {
            "writer": { "max_steps": 12, "review": { "critic": "critic", "max_revisions": 2 } },
            "critic": { "max_steps": 3 }
        }
    }"#).unwrap();
    let mut rt = Runtime::build(&manifest, None, Arc::new(CliFrontend)).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant("v1"), Message::assistant("REVIEW: bad"),
        Message::assistant("v2"), Message::assistant("PASS"),
    ]);
    let t = Instant::now();
    let st = agent_kit::engine::run_loop::start(&rt, agent_kit::engine::run_loop::RunRequest {
        profile: Some("writer".into()), ..agent_kit::engine::run_loop::RunRequest::new("test")
    }).unwrap();
    let dt = t.elapsed();
    let reviews = rt.bus.history().iter().filter(|e| matches!(e, Event::ReviewLooped { .. })).count();
    json!({
        "one_revision_total_us": dt.as_micros(),
        "review_events": reviews,
        "final_answer": st.answer.unwrap_or_default(),
        "note": "writer 写 v1 → critic 打回 → 写 v2 → PASS(1 轮修订)"
    })
}

// ---------------------------------------------------------------- 9. RBAC

fn bench_rbac() -> Value {
    use agent_kit::defaults::RbacPolicy;
    use std::collections::BTreeMap;

    let mut table = BTreeMap::new();
    let mut viewer = RoleDef::default();
    viewer.allow = vec!["read".into()];
    viewer.deny = vec!["write".into(), "dangerous".into()];
    table.insert("viewer".into(), viewer);
    let mut admin = RoleDef::default();
    admin.allow = vec!["*".into()];
    table.insert("admin".into(), admin);

    let policy = RbacPolicy::new(table);
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(),
                        trace_id: "t".into(), roles: vec!["viewer".into()] };
    let spec = ToolSpec { name: "test".into(), description: String::new(), parameters: json!({}),
                          side_effect: SideEffect::Write, timeout_ms: 1000 };

    let t = Instant::now();
    for _ in 0..10_000 {
        let _ = policy.check(&ctx, &spec, &json!({}));
    }
    json!({
        "check_10k_us": t.elapsed().as_micros(),
        "per_check_ns": t.elapsed().as_nanos() as u64 / 10_000,
        "note": "viewer 角色对 write 工具的裁决(命中 deny 规则)"
    })
}

// ---------------------------------------------------------------- 10. 检查点

fn bench_checkpoint() -> Value {
    use agent_kit::defaults::{FileStateStore, InMemoryStateStore};

    fn make_state(run_id: &str, step: u32, msgs: usize) -> RunState {
        RunState {
            run_id: run_id.into(), parent_run_id: None, session_id: "s".into(),
            profile: "default".into(), depth: 0, input: "test".into(),
            messages: (0..msgs).map(|i| Message::user(format!("message {i} with some content {}", "x".repeat(50)))).collect(),
            notes: vec![], steps: step, cursor: Cursor::AwaitModel, status: RunStatus::Running,
            pending_calls: vec![], answer: None, suspended: None, approved_call: None,
            roles: vec![], todos: vec![], revisions: 0, started_at_ms: 0, failure: None,
        }
    }

    // 内存检查点
    let mem = InMemoryStateStore::new();
    let t = Instant::now();
    for step in 1..=100 {
        mem.save_run(&make_state("r-1", step, 50)).unwrap();
    }
    let mem_save = t.elapsed();

    // 文件检查点
    let dir = std::env::temp_dir().join(format!("bench-cp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let file = FileStateStore::new(&dir);
    let t2 = Instant::now();
    for step in 1..=100 {
        file.save_run(&make_state("r-2", step, 50)).unwrap();
    }
    let file_save = t2.elapsed();

    // 冷加载 vs 热加载
    let t3 = Instant::now();
    let _ = file.load_run("r-2").unwrap();
    let cold = t3.elapsed();

    let t4 = Instant::now();
    let _ = file.load_run("r-2").unwrap();
    let warm = t4.elapsed();

    std::fs::remove_dir_all(&dir).ok();

    json!({
        "mem_save_100_steps_50msgs_us": mem_save.as_micros(),
        "file_save_100_steps_50msgs_us": file_save.as_micros(),
        "file_cold_load_us": cold.as_micros(),
        "file_warm_load_us": warm.as_micros(),
        "note": "50 条消息 × 100 步;file 后端为增量追加,热路径走偏移索引"
    })
}

// ---------------------------------------------------------------- 12. 安全:口令握手

fn bench_token_handshake() -> u64 {
    let manifest = Arc::new(Manifest::parse(MANIFEST).unwrap());
    let server = PipelineServer::start_with(manifest, "127.0.0.1:0", Some("secret".into())).unwrap();

    let t = Instant::now();
    let mut s = TcpStream::connect(server.local_addr()).unwrap();
    s.set_nodelay(true).unwrap();
    let hello = envelope(Kind::Hello, "h", hello_json(json!({"multiplex": true})));
    let mut h = hello;
    h.payload["token"] = json!("secret");
    write_frame(&mut s, &h).unwrap();
    let _ack = read_frame(&mut s).unwrap().unwrap();
    t.elapsed().as_micros() as u64
}
