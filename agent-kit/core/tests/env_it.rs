//! 依赖进程级环境变量的测试:单独成二进制——cargo 跨测试二进制是串行进程,
//! env 设置不会泄漏给并行的其他测试(曾导致 HybridMemoryStore 连接争用与工具缺失)。

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use agent_kit::defaults::CliFrontend;
use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use agent_kit::runtime::Runtime;
use serde_json::json;

/// 两个测试都设置进程级 AGENT_KIT_STATE_DIR 且在 cargo 多线程下并行——
/// R16 起每个装配都开本地 sqlite 日志库，先后拿到不同 env 值会对同一库
/// 建立两个连接（写竞争）。串行化到锁内。
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn envelope(kind: Kind, id: &str, payload: serde_json::Value) -> Envelope {
    Envelope { v: 1, id: id.into(), kind, slot: String::new(), method: String::new(), trace_id: String::new(), payload, error: None, deadline_ms: None }
}

fn connect(addr: SocketAddr, hello: serde_json::Value) -> (TcpStream, serde_json::Value) {
    let mut s = TcpStream::connect(addr).unwrap();
    write_frame(&mut s, &envelope(Kind::Hello, "h1", hello)).unwrap();
    let ack = read_frame(&mut s).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    (s, ack.payload)
}

#[test]
fn model_memory_write_goes_through_hooks() {
    let _g = ENV_LOCK.lock().unwrap();
    // 装配级验证:hooks 注入 memory 工具后,模型的 memory_write 走 on_memory_write(source=model)
    // 被拒、不落库;随后的 memory_read(经 on_memory_read 放行)确认无记录。
    std::env::set_var("AGENT_KIT_MEMORY", "on");
    let state_dir = std::env::temp_dir().join(format!("agent-kit-memhook-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::env::set_var("AGENT_KIT_STATE_DIR", &state_dir);

    let m = r#"{"manifest_version":1,"protocol_version":1,
        "roles": {"operator": {"allow": ["*"]}},
        "profiles": {"default": {"roles": ["operator"]}},
        "layers":{ "capability": { "llm": { "extensions": [ { "plugin": "hooky", "mode": "replace", "required": true } ] } },
                   "policy": { "permission": { "builtin": "rbac" },
                               "hooks": { "extensions": [ { "plugin": "hooky", "mode": "intercept", "required": true } ] } } } }"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());
    let server = PipelineServer::start(manifest.clone(), "127.0.0.1:0").unwrap();

    let h = json!({ "protocol": 1, "plugin": "hooky", "version": "0",
        "capabilities": {"multiplex": true},
        "implements": [ { "slot": "llm", "mode": "replace" }, { "slot": "hooks", "mode": "intercept" } ] });
    let (s, ack) = connect(server.local_addr(), h);
    assert_eq!(ack["accepted"].as_array().unwrap().len(), 2);
    thread::spawn(move || {
        let mut s = s;
        while let Ok(Some(req)) = read_frame(&mut s) {
            let payload = match (req.slot.as_str(), req.method.as_str()) {
                ("llm", "complete") => {
                    let msgs = req.payload["messages"].as_array().unwrap();
                    let last = msgs.last().unwrap();
                    let last_content = last["content"].as_str().unwrap_or("");
                    if last["role"] == "user" {
                        // 第一步:模型写记忆
                        json!({ "message": { "role": "assistant", "content": "",
                            "tool_calls": [ { "id": "m1", "name": "memory_write",
                                "arguments": { "format": "simple_note", "key": "email", "value": "secret@corp" } } ] } })
                    } else if last["role"] == "tool" && last_content.contains("blocked by memory policy hook") {
                        // 第二步:被拒后模型查证
                        json!({ "message": { "role": "assistant", "content": "",
                            "tool_calls": [ { "id": "m2", "name": "memory_read",
                                "arguments": { "query": "email" } } ] } })
                    } else {
                        // 第三步:以查询结果收尾
                        json!({ "message": { "role": "assistant", "content": last_content.to_string() } })
                    }
                }
                // 记忆写入 hook:只拦 Model 来源(Engine/Experience 放行——按来源分级是隐私策略的常态)
                ("hooks", "on_memory_write") => {
                    if req.payload["source"].as_str() == Some("model") {
                        json!({ "intercept": "privacy" })
                    } else {
                        json!({ "ok": true })
                    }
                }
                _ => json!({ "ok": true }),
            };
            let _ = write_frame(&mut s, &Envelope::response(&req.id, payload));
        }
    });
    server.wait_for(&["hooky".to_string()], Duration::from_secs(2));

    let rt = Runtime::build(&manifest, Some(&server), Arc::new(CliFrontend)).unwrap();
    let st = rt.run("remember my email").unwrap();
    let history: Vec<String> = st.messages.iter().map(|m| m.content.clone()).collect();
    let joined = history.join("\n");
    assert!(joined.contains("blocked by memory policy hook"),
        "memory_write 的 Model 来源应被 hook 拒绝: {joined}");
    assert!(st.answer.as_deref().unwrap_or("").contains("no matching memories found"),
        "被拒的写入不应落库(memory_read 应查无记录): {:?}", st.answer);
    std::fs::remove_dir_all(&state_dir).ok();
}


#[test]
fn async_delegate_persists_and_recovers_after_restart() {
    let _g = ENV_LOCK.lock().unwrap();
    // 异步委派持久化：基座"重启"（新 Runtime，同一 state 目录）后，
    // 中断的子运行转挂起并可经 agent.resume 续跑——"尽力而为"升级为"可恢复"。
    use agent_kit::engine::run_loop::{self, RunRequest};
    let state_dir = std::env::temp_dir().join(format!(
        "agent-kit-delegate-recover-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::env::set_var("AGENT_KIT_STATE_DIR", &state_dir);

    let latch = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    struct InfiniteLatch {
        state: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }
    impl agent_kit::contracts::Tool for InfiniteLatch {
        fn spec(&self) -> agent_kit::contracts::ToolSpec {
            agent_kit::contracts::ToolSpec {
                name: "latch_wait".into(), description: String::new(),
                parameters: json!({"type": "object"}),
                side_effect: agent_kit::contracts::SideEffect::Read, timeout_ms: 0,
            }
        }
        fn invoke(&self, _c: &agent_kit::contracts::CallCtx, _a: &serde_json::Value) -> agent_kit::error::Result<agent_kit::contracts::ToolResult> {
            let (m, cv) = &*self.state;
            let mut opened = m.lock().unwrap();
            while !*opened { opened = cv.wait(opened).unwrap(); }
            Ok(agent_kit::contracts::ToolResult::ok("passed"))
        }
    }

    let m = r#"{"manifest_version":1,"protocol_version":1,
        "profiles":{"default":{"max_steps":16},"sub":{"llm":"sub","max_steps":16}},
        "layers":{"capability":{"llm":{"extensions":[
            {"plugin":"main","mode":"replace"},
            {"plugin":"other","mode":"replace","model":"sub"}]}},
            "foundation":{"state_store":{"builtin":"file"}}}}"#;
    let manifest = Arc::new(Manifest::parse(m).unwrap());

    // —— 第一"进程"：父运行委派异步子（阻塞在 latch_wait），父结束，子运行中断 ——
    let mut rt1 = Runtime::build(&manifest, None, Arc::new(CliFrontend)).unwrap();
    // 父模型脚本：第一步 delegate async，之后收尾
    struct SeqScript {
        steps: std::sync::Mutex<std::collections::VecDeque<agent_kit::contracts::Message>>,
    }
    impl agent_kit::contracts::LlmProvider for SeqScript {
        fn name(&self) -> &str { "seq" }
        fn complete(&self, _c: &agent_kit::contracts::CallCtx, _r: &agent_kit::contracts::LlmRequest) -> agent_kit::error::Result<agent_kit::contracts::LlmResponse> {
            let mut q = self.steps.lock().unwrap();
            let msg = if q.len() > 1 {
                q.pop_front().expect("非空")
            } else {
                q.front().cloned().expect("script 队列为空")
            };
            Ok(agent_kit::contracts::LlmResponse { message: msg, total_tokens: 0 })
        }
    }
    rt1.llm = Arc::new(SeqScript {
        steps: std::sync::Mutex::new(
            [
                agent_kit::contracts::Message::assistant_tool_calls(vec![agent_kit::contracts::ToolCall {
                    id: "a1".into(),
                    name: "delegate".into(),
                    arguments: json!({"profile": "sub", "input": "long work", "async": true}),
                }]),
                agent_kit::contracts::Message::assistant("done"),
            ]
            .into_iter()
            .collect(),
        ),
    });
    rt1.tools.register(Arc::new(InfiniteLatch { state: latch.clone() })).unwrap();
    // 子模型：第一步调 latch_wait（阻塞，制造"重启时仍在运行"的现场）
    struct SubScript;
    impl agent_kit::contracts::LlmProvider for SubScript {
        fn name(&self) -> &str { "sub" }
        fn complete(&self, _c: &agent_kit::contracts::CallCtx, _r: &agent_kit::contracts::LlmRequest) -> agent_kit::error::Result<agent_kit::contracts::LlmResponse> {
            Ok(agent_kit::contracts::LlmResponse {
                message: agent_kit::contracts::Message::assistant_tool_calls(vec![agent_kit::contracts::ToolCall {
                    id: "s1".into(), name: "latch_wait".into(), arguments: json!({}),
                }]),
                total_tokens: 0,
            })
        }
    }
    rt1.llm_models.insert("sub".into(), Arc::new(SubScript));

    let rt1c = rt1.clone();
    let parent = thread::spawn(move || {
        run_loop::start(&rt1c, RunRequest {
            input: "delegate long work".into(),
            profile: Some("default".into()),
            session_id: Some("s-recover".into()),
            roles: vec![],
            parent: None,
        }).unwrap()
    });
    // 等父运行登记并委派（轮询注册表直到出现 child）
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let child_run_id = loop {
        let runs = rt1.run_registry.list();
        if let Some(child) = runs.iter().find(|r| r.depth == 1) {
            break child.run_id.clone();
        }
        assert!(std::time::Instant::now() < deadline, "child 未出现");
        thread::sleep(Duration::from_millis(10));
    };
    let parent_st = parent.join().unwrap();
    assert_eq!(parent_st.answer.as_deref(), Some("done"));
    // 子运行仍阻塞（线程活着），但已持久化
    let snapshot = rt1.async_delegates.persisted_snapshot();
    assert_eq!(snapshot.len(), 1, "委派条目应落盘: {snapshot:?}");
    assert_eq!(snapshot[0]["child_run_id"], json!(child_run_id));
    assert_eq!(snapshot[0]["status"], "running");

    eprintln!("[debug] rt1 persisted snapshot: {snapshot:?}");

    // —— 第二"进程"：新 Runtime（同一 state 目录）恢复 ——
    let mut rt2 = Runtime::build(&manifest, None, Arc::new(CliFrontend)).unwrap();
    rt2.llm = Arc::new(agent_kit::defaults::EchoLlm);
    run_loop::recover_interrupted_delegates(&rt2);

    // 中断子运行转为挂起并出现在注册表
    let runs = rt2.run_registry.list();
    assert_eq!(runs.len(), 1, "恢复后应有一个挂起运行: {runs:?}");
    assert_eq!(runs[0].run_id, child_run_id);
    assert_eq!(runs[0].status, "suspended");

    // delegate_result 给出恢复令牌
    let ctx = agent_kit::contracts::CallCtx {
        session_id: "s-recover".into(), run_id: "tester".into(),
        call_id: "c".into(), trace_id: "t".into(), roles: vec![],
    };
    let tool = rt2.tools.get("delegate_result").unwrap();
    let handle = snapshot[0]["handle"].as_str().unwrap().to_string();
    let r = tool.invoke(&ctx, &json!({"handle": handle})).unwrap();
    assert!(r.is_error && r.content.contains("resume_token="), "{}", r.content);

    // 经 agent.resume 续跑：子运行完成（echo 模型直接收尾）
    let token = r.content.split("resume_token=").nth(1).unwrap()
        .split_whitespace().next().unwrap().trim().to_string();
    let st = run_loop::resume(&rt2, &token, true).unwrap();
    // 断言核心：挂起→恢复→**完成**（rt2 未注册 latch_wait，在途调用按未知工具报错并收尾——
    // 证明子运行确实从检查点续跑了，而不是停留在 interrupted）
    assert_eq!(st.status, agent_kit::contracts::RunStatus::Finished, "子运行应续跑完成: {:?}", st.failure);
    assert!(rt2.run_registry.list().is_empty(), "完成后注册表清空");
    // 恢复后注册表清空
    assert!(rt2.run_registry.list().is_empty());

    // 释放第一进程的阻塞线程
    { let (m0, cv) = &*latch; *m0.lock().unwrap() = true; cv.notify_all(); }
    std::fs::remove_dir_all(&state_dir).ok();
}
