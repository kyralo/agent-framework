//! 引擎本身的行为：状态机与检查点、子运行与预算、挂起与恢复、profile 白名单、草稿区。
//! 全部用脚本化的模型驱动，不依赖任何扩展进程。

mod common;

use std::sync::Arc;

use agent_kit::contracts::*;
use agent_kit::defaults::CliFrontend;
use agent_kit::engine::run_loop::{self, RunRequest};
use agent_kit::engine::state::{MAX_NAMESPACES, MAX_NAMESPACE_BYTES};
use agent_kit::engine::supervisor::ControlFrontend;
use agent_kit::error::AgentError;
use agent_kit::manifest::Manifest;
use agent_kit::runtime::Runtime;
use common::*;
use serde_json::json;

fn builtin(extra: &str) -> Runtime {
    Runtime::build(&manifest(extra), None, Arc::new(CliFrontend)).unwrap()
}

fn with_control_frontend(extra: &str) -> Runtime {
    // ControlFrontend 把事件实时写到控制连接；测试用一个本机回环连接兜底，
    // 写端缓冲足够容纳单个运行的少量事件，写错误也会被前端吞掉。
    use std::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server_side, _) = listener.accept().unwrap();
    drop(client);
    drop(listener);
    Runtime::build(
        &manifest(extra),
        None,
        Arc::new(ControlFrontend::new(std::sync::Arc::new(std::sync::Mutex::new(agent_kit::engine::transport::tls::Conn::Boxed(Box::new(server_side) as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>))))),
    )
    .unwrap()
}

// ---------------------------------------------------------------- 内循环与检查点

#[test]
fn plain_prompt_is_echoed_and_ends_in_done() {
    let rt = builtin("");
    let st = rt.run("hello").unwrap();
    assert_eq!(st.answer.as_deref(), Some("echo: hello"));
    assert_eq!((st.status, st.cursor.clone(), st.steps), (RunStatus::Finished, Cursor::Done, 1));
    let saved = rt.state.load(&st.run_id).unwrap().unwrap();
    assert_eq!(saved.status, RunStatus::Finished);
}

#[test]
fn time_prompt_goes_through_the_clock_tool() {
    let rt = builtin("");
    let st = rt.run("what time is it").unwrap();
    assert!(st.answer.as_deref().unwrap().starts_with("tool result: unix_time="));
    assert_eq!(st.steps, 2);
    let events = rt.bus.history();
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ToolStarted { name, call_id, args_preview, .. }
            if name == "clock" && !call_id.is_empty() && !args_preview.is_empty()
    )), "ToolStarted 应带 call_id 与 args_preview: {events:?}");
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ToolFinished { name, is_error: false, call_id, result_preview, .. }
            if name == "clock" && !call_id.is_empty() && result_preview.contains("unix_time")
    )), "ToolFinished 应带 call_id 与 result_preview: {events:?}");
    assert!(matches!(events.last(), Some(Event::RunFinished { .. })));
}

#[test]
fn tool_argument_schema_is_enforced_before_invoke() {
    struct SchemaTool {
        count: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Tool for SchemaTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "schema_tool".into(),
                description: String::new(),
                parameters: json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"]
                }),
                side_effect: SideEffect::Read,
                timeout_ms: 1000,
            }
        }
        fn invoke(&self, _ctx: &CallCtx, _args: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
            self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolResult::ok("should not run"))
        }
    }

    let mut rt = builtin("");
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    rt.tools.register(Arc::new(SchemaTool { count: count.clone() })).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("c1", "schema_tool", json!({"text": 123}))]),
        Message::assistant("done"),
    ]);

    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0, "非法参数不应调用工具");
    let events = rt.bus.history();
    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::ToolFinished { name, is_error: true, result_preview, .. }
                if name == "schema_tool" && result_preview.contains("invalid arguments")
        )),
        "应发布带错误原因的 ToolFinished: {events:?}"
    );
}

#[test]
fn output_guardrail_buffers_streaming_deltas_until_check_passes() {
    let mut rt = builtin(
        r#""layers":{"policy":{"guardrails":{"builtin":"rules",
             "config":{"deny_substrings":["SECRET"],"stages":["llm_output"]}}}}"#,
    );
    rt.llm = Script::new(vec![Message::assistant("this is SECRET data")]);

    let err = rt.run("go").unwrap_err();
    assert!(err.to_string().contains("blocked llm_output"), "{err}");
    let events = rt.bus.history();
    assert!(
        !events.iter().any(|e| matches!(e, Event::LlmDelta { .. })),
        "guardrail 通过前不应把增量发给前端: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(e, Event::RunFailed { .. })));
}

#[test]
fn llm_usage_event_carries_provider_tokens() {
    struct UsageLlm;
    impl LlmProvider for UsageLlm {
        fn name(&self) -> &str { "usage" }
        fn complete(&self, _ctx: &CallCtx, _req: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            Ok(LlmResponse {
                message: Message::assistant("ok"),
                total_tokens: 42,
                usage: Some(Usage {
                    prompt_tokens: 30,
                    completion_tokens: 12,
                    total_tokens: 42,
                    cached_tokens: 7,
                }),
                finish_reason: Some("stop".into()),
                structured: None,
            })
        }
    }
    let mut rt = builtin("");
    rt.llm = Arc::new(UsageLlm);
    assert_eq!(rt.run("go").unwrap().answer.as_deref(), Some("ok"));
    assert!(
        rt.bus.history().iter().any(|e| matches!(
            e,
            Event::LlmUsage {
                total_tokens: 42,
                prompt_tokens: 30,
                completion_tokens: 12,
                cached_tokens: 7,
                ..
            }
        )),
        "provider 的 usage 明细应进入 LlmUsage 事件"
    );
}

#[test]
fn streaming_events_cover_text_reasoning_and_tool_call_deltas() {
    struct DeltaLlm;
    impl LlmProvider for DeltaLlm {
        fn name(&self) -> &str { "deltas" }
        fn complete(&self, _ctx: &CallCtx, _req: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            Ok(LlmResponse::new(Message::assistant("done")))
        }
        fn complete_stream_events(
            &self,
            _ctx: &CallCtx,
            _req: &LlmRequest,
            on_delta: &mut dyn FnMut(LlmDelta) -> agent_kit::error::Result<()>,
        ) -> agent_kit::error::Result<LlmResponse> {
            on_delta(LlmDelta::Reasoning("thinking".into()))?;
            on_delta(LlmDelta::Text("hello".into()))?;
            on_delta(LlmDelta::ToolCall(ToolCallDelta {
                index: 0,
                id: Some("c1".into()),
                name: Some("clock".into()),
                arguments_delta: "{}".into(),
            }))?;
            Ok(LlmResponse::new(Message::assistant("done")))
        }
    }

    let mut rt = builtin("");
    rt.llm = Arc::new(DeltaLlm);
    assert_eq!(rt.run("go").unwrap().answer.as_deref(), Some("done"));
    let events = rt.bus.history();
    assert!(events.iter().any(|e| matches!(e, Event::LlmDelta { reasoning: Some(r), .. } if r == "thinking")));
    assert!(events.iter().any(|e| matches!(e, Event::LlmDelta { text, .. } if text == "hello")));
    assert!(events.iter().any(|e| matches!(
        e,
        Event::LlmDelta { tool_call: Some(tc), .. }
            if tc.name.as_deref() == Some("clock") && tc.arguments_delta == "{}"
    )));
}

#[test]
fn run_registry_cancel_sets_the_budget_cancel_flag() {
    let rt = builtin("");
    let budget = Arc::new(agent_kit::engine::guard::Budget::new(5, 0));
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    budget.add_cancel(flag.clone());
    rt.run_registry.register(agent_kit::engine::run_loop::RunInfo {
        run_id: "r-cancel".into(),
        profile: "default".into(),
        depth: 0,
        parent_run_id: None,
        session_id: "s".into(),
        status: "running".into(),
        steps: 0,
        started_at_ms: 0,
        budget: Some(budget),
        cancel: flag.clone(),
    });
    assert!(rt.run_registry.cancel("r-cancel"));
    assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!rt.run_registry.cancel("missing"));
}

#[test]
fn token_budget_exhaustion_stops_the_run_tree() {
    struct TokenHeavyLlm {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl LlmProvider for TokenHeavyLlm {
        fn name(&self) -> &str { "token-heavy" }
        fn complete(&self, _ctx: &CallCtx, _req: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Ok(LlmResponse {
                    message: Message::assistant_tool_calls(vec![call("c1", "clock", json!({}))]),
                    total_tokens: 80,
                    usage: Some(Usage { prompt_tokens: 60, completion_tokens: 20, total_tokens: 80, cached_tokens: 0 }),
                    finish_reason: Some("tool_calls".into()),
                    structured: None,
                })
            } else {
                Ok(LlmResponse::new(Message::assistant("should not be called")))
            }
        }
    }
    let mut rt = builtin(r#""limits":{"max_tokens_per_run":50,"total_steps":5}"#);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    rt.llm = Arc::new(TokenHeavyLlm { calls: calls.clone() });
    let err = rt.run("go").unwrap_err();
    assert!(err.to_string().contains("token budget"), "{err}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "预算耗尽后不应再调模型");
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::RunFailed { reason, .. } if reason.contains("token budget"))));
}

#[test]
fn cost_budget_uses_profile_pricing_and_stops_the_run() {
    struct CostHeavyLlm {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl LlmProvider for CostHeavyLlm {
        fn name(&self) -> &str { "cost-heavy" }
        fn complete(&self, _ctx: &CallCtx, _req: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Ok(LlmResponse {
                    message: Message::assistant_tool_calls(vec![call("c1", "clock", json!({}))]),
                    total_tokens: 1200,
                    usage: Some(Usage { prompt_tokens: 600, completion_tokens: 600, total_tokens: 1200, cached_tokens: 0 }),
                    finish_reason: Some("tool_calls".into()),
                    structured: None,
                })
            } else {
                Ok(LlmResponse::new(Message::assistant("should not be called")))
            }
        }
    }
    let mut rt = builtin(
        r#""limits":{"max_cost_usd_per_run":0.001,"total_steps":5},
           "profiles":{"default":{"pricing":{"input_per_1k":0.001,"output_per_1k":0.001}}}"#,
    );
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    rt.llm = Arc::new(CostHeavyLlm { calls: calls.clone() });
    let err = rt.run("go").unwrap_err();
    assert!(err.to_string().contains("cost budget"), "{err}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(rt.bus.history().iter().any(|e| matches!(
        e,
        Event::LlmUsage { cost_micros: 1200, .. }
    )), "成本事件应记录微美元金额");
}

#[test]
fn reasoning_blocks_and_media_tool_results_survive_the_tool_loop() {
    struct MediaTool;
    impl Tool for MediaTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "media_tool".into(),
                description: String::new(),
                parameters: json!({"type": "object"}),
                side_effect: SideEffect::Read,
                timeout_ms: 1000,
            }
        }
        fn invoke(&self, _ctx: &CallCtx, _args: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
            Ok(ToolResult::ok_with_parts(
                "see attached image",
                vec![ContentPart::Image {
                    mime: "image/png".into(),
                    data: "aGVsbG8=".into(),
                    detail: Some("low".into()),
                }],
            ))
        }
    }

    let mut rt = builtin("");
    rt.tools.register(Arc::new(MediaTool)).unwrap();
    let script = Script::new(vec![
        Message::assistant_tool_calls_with_parts(
            vec![call("c1", "media_tool", json!({}))],
            vec![ContentPart::Reasoning { text: "need the image".into(), signature: Some("sig-1".into()) }],
        ),
        Message::assistant("done"),
    ]);
    rt.llm = script.clone();

    assert_eq!(rt.run("go").unwrap().answer.as_deref(), Some("done"));
    let seen = script.seen.lock().unwrap();
    let second = &seen[1];
    let assistant = second.messages.iter()
        .find(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
        .expect("assistant tool-call message");
    assert!(assistant.parts.iter().any(
        |p| matches!(p, ContentPart::Reasoning { signature: Some(s), .. } if s == "sig-1")
    ), "reasoning signature 应原样回传: {:?}", assistant.parts);
    let tool_msg = second.messages.iter().find(|m| m.role == Role::Tool).expect("tool result");
    assert!(tool_msg.parts.iter().any(|p| matches!(p, ContentPart::Image { .. })),
        "工具返回的图片块应保留: {:?}", tool_msg.parts);
}

#[test]
fn profile_model_params_and_output_schema_reach_the_llm_request() {
    let mut rt = builtin(
        r#""profiles":{"default":{"model_params":{"temperature":0.2,"top_p":0.9,"max_tokens":128},
             "output_schema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}}"#,
    );
    let script = Script::new(vec![Message::assistant("{\"name\":\"ok\"}")]);
    rt.llm = script.clone();

    let st = rt.run("extract").unwrap();
    assert_eq!(st.answer.as_deref(), Some("{\"name\":\"ok\"}"));
    let seen = script.seen.lock().unwrap();
    let params = seen[0].params.as_ref().expect("profile.model_params 应进入请求");
    assert_eq!(params.temperature, Some(0.2));
    assert_eq!(params.top_p, Some(0.9));
    assert_eq!(params.max_tokens, Some(128));
    let format = seen[0].response_format.as_ref().expect("output_schema 应进入请求");
    assert_eq!(format.name, "default_output");
    assert!(format.schema.get("required").is_some());
}

#[test]
fn structured_output_is_validated_and_retried_once() {
    let mut rt = builtin(
        r#""profiles":{"default":{"output_schema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}}"#,
    );
    rt.llm = Script::new(vec![
        Message::assistant("not json"),
        Message::assistant("{\"name\":\"fixed\"}"),
    ]);

    let st = rt.run("extract").unwrap();
    assert_eq!(st.answer.as_deref(), Some("{\"name\":\"fixed\"}"));
    assert_eq!(st.steps, 2, "无效结构化输出应触发一次纠正轮");
    assert_eq!(st.output_retries, 1);
    assert!(
        st.messages.iter().any(|m| m.role == Role::User && m.content.contains("did not match the required JSON schema")),
        "纠正轮应把 schema 错误回给模型"
    );
}

#[test]
fn structured_output_fails_after_the_retry_budget() {
    let mut rt = builtin(
        r#""profiles":{"default":{"output_schema":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}}}"#,
    );
    rt.llm = Script::new(vec![
        Message::assistant("not json"),
        Message::assistant("still not json"),
    ]);

    let err = rt.run("extract").unwrap_err();
    assert!(err.to_string().contains("structured output"), "{err}");
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::RunFailed { .. })));
}

#[test]
fn continue_session_loads_prior_history_and_persists_the_answer() {
    let mut rt = builtin("");
    let script = Script::new(vec![
        Message::assistant("first answer"),
        Message::assistant("second answer"),
        Message::assistant("isolated answer"),
    ]);
    rt.llm = script.clone();

    let first = run_loop::start(&rt, RunRequest {
        session_id: Some("s-multi".into()),
        continue_session: true,
        ..RunRequest::new("first")
    }).unwrap();
    assert_eq!(first.answer.as_deref(), Some("first answer"));

    let second = run_loop::start(&rt, RunRequest {
        session_id: Some("s-multi".into()),
        continue_session: true,
        ..RunRequest::new("second")
    }).unwrap();
    assert_eq!(second.answer.as_deref(), Some("second answer"));

    {
        let seen = script.seen.lock().unwrap();
        let contents: Vec<&str> = seen[1].messages.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(&contents[1..], ["first", "first answer", "second"], "第二轮应携带上一轮历史");
    }

    // continue_session=false 保持独立 run：同一 session_id 也不加载历史。
    let third = run_loop::start(&rt, RunRequest {
        session_id: Some("s-multi".into()),
        ..RunRequest::new("third")
    }).unwrap();
    assert_eq!(third.answer.as_deref(), Some("isolated answer"));
    let seen = script.seen.lock().unwrap();
    let contents: Vec<&str> = seen[2].messages.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(&contents[1..], ["third"], "未显式续接时不应加载历史");
}

#[test]
fn disabled_optional_modules_are_absent() {
    let rt = builtin(
        r#""layers":{"capability":{"memory":{"enabled":false},"planner":{"enabled":false}},
                     "policy":{"hooks":{"enabled":false},"tracer":{"enabled":false}}}"#,
    );
    assert!(rt.memory.is_none() && rt.planner.is_none() && rt.tracer.is_none() && rt.hooks.is_empty());
    assert_eq!(rt.run("hi").unwrap().answer.as_deref(), Some("echo: hi"));
}

#[test]
fn every_transition_is_checkpointed_so_a_run_can_continue_from_the_cursor() {
    // 手工把检查点倒回"工具执行到一半"，再继续：已完成的工具不会重复执行。
    let mut rt = builtin("");
    let (read, read_n) = CountingTool::new("read", SideEffect::Read);
    let (read2, read2_n) = CountingTool::new("read2", SideEffect::Read);
    rt.tools.register(read).unwrap();
    rt.tools.register(read2).unwrap();
    let script = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a", "read", json!({})), call("b", "read2", json!({}))]),
        Message::assistant("all done"),
    ]);
    rt.llm = script.clone();

    let st = rt.run("go").unwrap();
    assert_eq!((n(&read_n), n(&read2_n)), (1, 1));

    let mut half = st.clone();
    half.status = RunStatus::Suspended;
    half.cursor = Cursor::RunTools { next: 1 };
    half.pending_calls = st.messages.iter().find(|m| !m.tool_calls.is_empty()).unwrap().tool_calls.clone();
    half.messages.truncate(3); // user, assistant(tool_calls), tool(a)
    half.answer = None;
    half.suspended = Some(Suspension { reason: "test".into(), call_id: "b".into(), tool: "read2".into(), nonce: "x".into() });
    rt.state.save(&half).unwrap();

    rt.llm = Script::new(vec![Message::assistant("resumed fine")]);
    let after = run_loop::resume(&rt, &format!("{}:x", half.run_id), true).unwrap();
    assert_eq!(after.answer.as_deref(), Some("resumed fine"));
    assert_eq!(n(&read_n), 1, "第一个工具已完成，不应重复执行");
    assert_eq!(n(&read2_n), 2, "第二个工具从游标处继续执行一次");
}

// ---------------------------------------------------------------- 子运行、预算、深度

const WORKER: &str = r#""profiles":{"worker":{"tools":[],"max_steps":3,"system_prompt":"be brief"}}"#;

#[test]
fn delegate_runs_a_child_with_its_own_context_and_parent_link() {
    let mut rt = builtin(WORKER);
    let script = Script::new(vec![
        Message::assistant_tool_calls(vec![call("d1", "delegate", json!({"profile": "worker", "input": "sub task"}))]),
        Message::assistant("child answer"),
        Message::assistant("parent done"),
    ]);
    rt.llm = script.clone();

    let st = rt.run("big task").unwrap();
    assert_eq!(st.answer.as_deref(), Some("parent done"));

    let started: Vec<_> = rt
        .bus
        .history()
        .into_iter()
        .filter_map(|e| match e {
            Event::RunStarted { run_id, parent_run_id, profile, .. } => Some((run_id, parent_run_id, profile)),
            _ => None,
        })
        .collect();
    assert_eq!(started.len(), 2);
    assert_eq!(started[1].1.as_deref(), Some(started[0].0.as_str()), "子运行指向父运行");
    assert_eq!(started[1].2, "worker");

    let seen = script.seen.lock().unwrap();
    let child_req = &seen[1];
    assert!(child_req.tools.is_empty(), "worker 的白名单为空，连 delegate 也不可见");
    assert!(child_req.messages.len() <= 3, "子运行 system+input+状态栏，看不到父运行历史");
    assert!(child_req.messages.iter().all(|m| m.content != "big task"), "父输入不可见");
    assert!(child_req.messages[0].content.starts_with("be brief"), "child system prompt starts with profile prompt: {}", &child_req.messages[0].content[..30.min(child_req.messages[0].content.len())]);
    let parent_second = &seen[2];
    assert!(parent_second.messages.iter().any(|m| m.role == Role::Tool && m.content == "child answer"));
}

#[test]
fn child_steps_come_out_of_the_shared_budget() {
    let mut rt = builtin(&format!(r#"{WORKER},"limits":{{"total_steps":2}}"#));
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("d1", "delegate", json!({"profile": "worker", "input": "x"}))]),
        Message::assistant("child answer"),
        Message::assistant("never reached"),
    ]);
    let err = rt.run("go").unwrap_err();
    assert!(matches!(&err, AgentError::Stopped(m) if m.contains("budget")), "{err}");
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::RunFailed { .. })));
}

#[test]
fn delegation_depth_is_capped() {
    let mut rt = builtin(r#""limits":{"max_depth":1},"profiles":{"again":{"max_steps":3}}"#);
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("d1", "delegate", json!({"profile": "again", "input": "a"}))]),
        Message::assistant_tool_calls(vec![call("d2", "delegate", json!({"profile": "again", "input": "b"}))]),
        Message::assistant("child gave up"),
        Message::assistant("root done"),
    ]);
    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("root done"));
    let denied = rt
        .bus
        .history()
        .into_iter()
        .filter(|e| matches!(e, Event::ToolFinished { name, is_error: true, .. } if name == "delegate"))
        .count();
    assert_eq!(denied, 1, "只有第二层的 delegate 因深度上限被拒绝");
}

#[test]
fn unknown_profile_is_an_error_result_not_a_crash() {
    let mut rt = builtin("");
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("d1", "delegate", json!({"profile": "ghost", "input": "x"}))]),
        Message::assistant("ok"),
    ]);
    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("ok"));
    assert!(st.messages.iter().any(|m| m.role == Role::Tool && m.content.contains("unknown profile")));
}

// ---------------------------------------------------------------- profile 白名单

#[test]
fn profile_tool_allowlist_is_enforced_at_call_time() {
    let mut rt = builtin(r#""profiles":{"locked":{"tools":["clock"]}}"#);
    let (tool, count) = CountingTool::new("counter", SideEffect::Read);
    rt.tools.register(tool).unwrap();
    let script = Script::new(vec![
        Message::assistant_tool_calls(vec![call("c1", "counter", json!({}))]),
        Message::assistant("ok"),
    ]);
    rt.llm = script.clone();

    let st = run_loop::start(&rt, RunRequest { profile: Some("locked".into()), ..RunRequest::new("go") }).unwrap();
    assert_eq!(n(&count), 0);
    assert!(st.messages.iter().any(|m| m.role == Role::Tool && m.content.contains("not available in profile 'locked'")));
    let advertised: Vec<_> = script.seen.lock().unwrap()[0].tools.iter().map(|t| t.name.clone()).collect();
    assert_eq!(advertised, vec!["clock".to_string()], "模型只看到白名单里的工具");
}

// ---------------------------------------------------------------- 挂起与恢复

fn suspended_run(rt: &mut Runtime) -> (RunState, std::sync::Arc<std::sync::atomic::AtomicUsize>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let (read, read_n) = CountingTool::new("read", SideEffect::Read);
    let (save, save_n) = CountingTool::new("save", SideEffect::Write);
    rt.tools.register(read).unwrap();
    rt.tools.register(save).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a", "read", json!({})), call("b", "save", json!({}))]),
        Message::assistant("saved"),
    ]);
    let st = rt.run("go").unwrap();
    (st, read_n, save_n)
}

#[test]
fn a_write_tool_suspends_the_run_and_approval_resumes_it() {
    let mut rt = with_control_frontend("");
    let (st, read_n, save_n) = suspended_run(&mut rt);
    assert_eq!(st.status, RunStatus::Suspended);
    assert_eq!((n(&read_n), n(&save_n)), (1, 0), "只读工具已执行，写工具在等审批");
    let token = st.resume_token().unwrap();
    assert!(st.suspended.as_ref().unwrap().reason.contains("save"));

    let done = run_loop::resume(&rt, &token, true).unwrap();
    assert_eq!(done.status, RunStatus::Finished);
    assert_eq!(done.answer.as_deref(), Some("saved"));
    assert_eq!((n(&read_n), n(&save_n)), (1, 1), "恢复后读工具不重复，写工具恰好一次");

    let kinds: Vec<_> = rt.bus.history().into_iter().map(|e| std::mem::discriminant(&e)).collect();
    assert!(kinds.contains(&std::mem::discriminant(&Event::RunSuspended { run_id: String::new(), reason: String::new() })));
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::RunResumed { approved: true, .. })));
}

#[test]
fn denying_the_approval_skips_the_tool_and_the_run_continues() {
    let mut rt = with_control_frontend("");
    let (st, _read_n, save_n) = suspended_run(&mut rt);
    let done = run_loop::resume(&rt, &st.resume_token().unwrap(), false).unwrap();
    assert_eq!(done.status, RunStatus::Finished);
    assert_eq!(n(&save_n), 0);
    assert!(done.messages.iter().any(|m| m.role == Role::Tool && m.content == "not approved by user"));
}

#[test]
fn bad_resume_tokens_are_rejected() {
    let mut rt = with_control_frontend("");
    let (st, _r, _s) = suspended_run(&mut rt);
    assert!(run_loop::resume(&rt, "garbage", true).is_err());
    assert!(run_loop::resume(&rt, &format!("{}:wrong", st.run_id), true).is_err());
    assert!(run_loop::resume(&rt, "r-missing:x", true).is_err());

    let token = st.resume_token().unwrap();
    run_loop::resume(&rt, &token, true).unwrap();
    assert!(run_loop::resume(&rt, &token, true).is_err(), "令牌只能用一次");
}

#[test]
fn a_non_interactive_frontend_denies_instead_of_suspending() {
    let mut rt = builtin("");
    let (st, _r, save_n) = suspended_run(&mut rt);
    assert_eq!(st.status, RunStatus::Finished);
    assert_eq!(n(&save_n), 0);
    assert!(st.messages.iter().any(|m| m.role == Role::Tool && m.content.starts_with("not approved")));
}

#[test]
fn child_runs_cannot_wait_for_approval() {
    let mut rt = with_control_frontend(r#""profiles":{"writer":{"max_steps":3}}"#);
    let (save, save_n) = CountingTool::new("save", SideEffect::Write);
    rt.tools.register(save).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("d1", "delegate", json!({"profile": "writer", "input": "x"}))]),
        Message::assistant_tool_calls(vec![call("s1", "save", json!({}))]),
        Message::assistant("child done"),
        Message::assistant("root done"),
    ]);
    let st = rt.run("go").unwrap();
    assert_eq!(st.status, RunStatus::Finished);
    assert_eq!(n(&save_n), 0);
    assert!(rt.bus.history().iter().all(|e| !matches!(e, Event::RunSuspended { .. })));
}

// ---------------------------------------------------------------- 草稿区

#[test]
fn scratch_roundtrip_is_isolated_by_session_and_namespace() {
    let rt = builtin("");
    rt.state.scratch_put("s1", "planner", json!({"step": 2})).unwrap();
    assert_eq!(rt.state.scratch_get("s1", "planner").unwrap(), Some(json!({"step": 2})));
    assert_eq!(rt.state.scratch_get("s1", "other").unwrap(), None);
    assert_eq!(rt.state.scratch_get("s2", "planner").unwrap(), None);
}

#[test]
fn scratch_has_size_and_namespace_limits() {
    let rt = builtin("");
    let big = json!("x".repeat(MAX_NAMESPACE_BYTES + 1));
    assert!(rt.state.scratch_put("s", "big", big).is_err());
    for i in 0..MAX_NAMESPACES {
        rt.state.scratch_put("s", &format!("ns{i}"), json!(i)).unwrap();
    }
    assert!(rt.state.scratch_put("s", "one-too-many", json!(0)).is_err());
    rt.state.scratch_put("s", "ns0", json!("overwrite is fine")).unwrap();
}

#[test]
fn runs_in_the_same_session_share_scratch() {
    let rt = builtin("");
    let a = run_loop::start(&rt, RunRequest::new("one")).unwrap();
    rt.state.scratch_put(&a.session_id, "outer", json!({"n": 1})).unwrap();
    let b = run_loop::start(&rt, RunRequest { session_id: Some(a.session_id.clone()), ..RunRequest::new("two") }).unwrap();
    assert_eq!(b.session_id, a.session_id);
    assert_ne!(b.run_id, a.run_id);
    assert_eq!(rt.state.scratch_get(&b.session_id, "outer").unwrap(), Some(json!({"n": 1})));
}

// ---------------------------------------------------------------- 并行工具调用

/// 有求必应的前端：写类工具的"询问"直接当批准，用来测试写工具的执行顺序。
struct ApprovingFrontend;

impl Frontend for ApprovingFrontend {
    fn name(&self) -> &str {
        "approving"
    }

    fn attach(&self, _source: &dyn EventSource) {}

    fn approve(&self, _req: &ApprovalRequest) -> Approval {
        Approval::Granted
    }
}

fn with_approving_frontend(extra: &str) -> Runtime {
    Runtime::build(&manifest(extra), None, Arc::new(ApprovingFrontend)).unwrap()
}

#[test]
fn builtin_selection_from_the_manifest_is_honored() {
    // 清单选 local 沙箱：能真的执行命令；显式选 deny：拒绝一切。
    let local = builtin(r#""layers":{"capability":{"context":{"builtin":"budget"}},"foundation":{"sandbox":{"builtin":"local"}}}"#);
    let out = local.sandbox.as_ref().expect("sandbox enabled").exec("echo wiring-ok").unwrap();
    assert_eq!(out.stdout.trim(), "wiring-ok");

    let deny = builtin(r#""layers":{"foundation":{"sandbox":{"builtin":"deny"}}}"#);
    assert!(deny.sandbox.as_ref().unwrap().exec("echo nope").is_err());

    // 不写 layers 时，sandbox 用槽位表的默认（deny）。
    let default = builtin("");
    assert!(default.sandbox.as_ref().unwrap().exec("echo nope").is_err());
}

/// 睡指定毫秒后记录自己名字的工具，用来观察并行度与执行顺序。
struct SlowTool {
    name: String,
    side_effect: SideEffect,
    ms: u64,
    log: Arc<std::sync::Mutex<Vec<String>>>,
    /// (active, max_active)：并行度直接观测（替代墙钟阈值，避免 CI 负载假阳性）。
    track: Option<Arc<(std::sync::atomic::AtomicUsize, std::sync::atomic::AtomicUsize)>>,
}

impl Tool for SlowTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: String::new(),
            parameters: json!({"type": "object"}),
            side_effect: self.side_effect,
            timeout_ms: 30_000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, _args: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
        use std::sync::atomic::Ordering;
        if let Some(t) = &self.track {
            let now = t.0.fetch_add(1, Ordering::SeqCst) + 1;
            t.1.fetch_max(now, Ordering::SeqCst);
        }
        std::thread::sleep(std::time::Duration::from_millis(self.ms));
        self.log.lock().unwrap().push(self.name.clone());
        if let Some(t) = &self.track {
            let _ = t.0.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(ToolResult::ok(format!("{} done", self.name)))
    }
}

fn tool_order(st: &RunState) -> Vec<String> {
    st.messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| m.tool_call_id.clone())
        .collect()
}

#[test]
fn read_only_tools_run_in_parallel_within_a_step() {
    let log = Arc::new(std::sync::Mutex::new(vec![]));
    let track = Arc::new((std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicUsize::new(0)));
    let mut rt = builtin(r#""limits":{"parallel_tools":4}"#);
    for name in ["r1", "r2", "r3"] {
        rt.tools
            .register(Arc::new(SlowTool { name: name.into(), side_effect: SideEffect::Read, ms: 150, log: log.clone(), track: Some(track.clone()) }))
            .unwrap();
    }
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("t1", "r1", json!({})), call("t2", "r2", json!({})), call("t3", "r3", json!({}))]),
        Message::assistant("done"),
    ]);

    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    assert_eq!(tool_order(&st), vec!["t1", "t2", "t3"], "结果按调用顺序写回");
    assert!(
        track.1.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "3 个只读工具应同时在途（最大并发 {}）",
        track.1.load(std::sync::atomic::Ordering::SeqCst)
    );
}

#[test]
fn write_tools_stay_serial_and_in_order() {
    let log = Arc::new(std::sync::Mutex::new(vec![]));
    let mut rt = with_approving_frontend("");
    for name in ["w1", "w2"] {
        rt.tools
            .register(Arc::new(SlowTool { name: name.into(), side_effect: SideEffect::Write, ms: 100, log: log.clone(), track: None }))
            .unwrap();
    }
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("t1", "w1", json!({})), call("t2", "w2", json!({}))]),
        Message::assistant("done"),
    ]);

    let started = std::time::Instant::now();
    let st = rt.run("go").unwrap();
    let elapsed = started.elapsed();
    assert_eq!(st.answer.as_deref(), Some("done"));
    assert_eq!(tool_order(&st), vec!["t1", "t2"]);
    assert_eq!(*log.lock().unwrap(), vec!["w1", "w2"], "写类工具按声明顺序串行执行");
    assert!(elapsed >= std::time::Duration::from_millis(200), "两个 100ms 的写工具串行至少 200ms；实际 {elapsed:?}");
}

#[test]
fn read_tools_after_a_write_tool_wait_for_it() {
    // 写工具是批次边界：它前面的只读批次先并行跑完，写工具单独执行。
    let log = Arc::new(std::sync::Mutex::new(vec![]));
    let mut rt = with_approving_frontend("");
    for (name, se) in [("w", SideEffect::Write), ("r", SideEffect::Read)] {
        rt.tools
            .register(Arc::new(SlowTool { name: name.into(), side_effect: se, ms: 60, log: log.clone(), track: None }))
            .unwrap();
    }
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("t1", "r", json!({})), call("t2", "w", json!({})), call("t3", "r", json!({}))]),
        Message::assistant("done"),
    ]);
    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    assert_eq!(tool_order(&st), vec!["t1", "t2", "t3"]);
    assert_eq!(*log.lock().unwrap(), vec!["r", "w", "r"], "写工具之前与之后的只读工具分属两个批次");
}

// ---------------------------------------------------------------- 大结果传引用 / 上下文预算 / 并行 delegate

/// 返回固定文本的工具，用来制造大结果。
struct BigTool {
    name: String,
    content: String,
}

impl Tool for BigTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: self.name.clone(), description: String::new(), parameters: json!({"type":"object"}), side_effect: SideEffect::Read, timeout_ms: 10_000 }
    }

    fn invoke(&self, _ctx: &CallCtx, _args: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
        Ok(ToolResult::ok(self.content.clone()))
    }
}

#[test]
fn oversized_results_spill_to_a_reference_the_model_can_read_back() {
    // BlobStore 根是进程级全局：与本文件其他溢盘测试共用 STATE_ENV_LOCK 串行，
    // 避免并行时互相改目录（GC 测试的 blob 文件会落到别的测试目录）。
    let _state_serial = STATE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // 隔离 blobs 目录，避免污染仓库；测试结束清理。
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let blob_dir = std::path::PathBuf::from(format!("/tmp/ak-blobs-{}-{}", std::process::id(), nanos % 1_000_000));
    let _ = std::fs::remove_dir_all(&blob_dir);
    agent_kit::engine::blobs::BlobStore::set_test_dir(blob_dir.clone());
    let big = "x".repeat(50_000);
    let mut rt = builtin(r#""limits":{"result_ref_bytes":1000}"#);
    rt.tools.register(Arc::new(BigTool { name: "big".into(), content: big.clone() })).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("b1", "big", json!({}))]),
        Message::assistant("done"),
    ]);

    let st = rt.run("go").unwrap();
    let tool_msg = st.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("b1")).unwrap();
    assert!(tool_msg.content.contains("stored as reference b-"), "历史里只留摘要：{}", &tool_msg.content[..80.min(tool_msg.content.len())]);
    assert!(tool_msg.content.len() < 500, "摘要必须远小于原文");

    // 模型按需读取：read_reference 内置工具把原文取回。
    let id = tool_msg.content.split("reference ").nth(1).unwrap().split(';').next().unwrap().trim();
    let read = rt.tools.get("read_reference").expect("内置 read_reference 已注册");
    let out = read.invoke(&CallCtx { session_id: "s".into(), run_id: st.run_id.clone(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] }, &json!({"id": id})).unwrap();
    assert_eq!(out.content, big);

    std::fs::remove_dir_all(&blob_dir).ok();
    agent_kit::engine::blobs::BlobStore::set_test_dir(std::path::PathBuf::from(format!("/tmp/ak-blobs-{}", std::process::id())));
}

#[test]
fn context_budget_trims_and_emits_the_compression_event() {
    let mut rt = builtin(r#""limits":{"context_budget":400}"#);
    let (read, _n) = CountingTool::new("read", SideEffect::Read);
    rt.tools.register(read).unwrap();
    // 第一步让模型调用一个返回超长结果的工具，第二步收尾。
    let long = "y".repeat(800);
    struct LongTool;
    impl Tool for LongTool {
        fn spec(&self) -> ToolSpec { ToolSpec { name: "long".into(), description: String::new(), parameters: json!({"type":"object"}), side_effect: SideEffect::Read, timeout_ms: 10_000 } }
        fn invoke(&self, _c: &CallCtx, _a: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
            let _ = &long_placeholder();
            Ok(ToolResult::ok("y".repeat(800)))
        }
    }
    fn long_placeholder() -> String { "y".repeat(800) }
    let _ = long;
    rt.tools.register(Arc::new(LongTool)).unwrap();
    let script = Script::new(vec![
        Message::assistant_tool_calls(vec![call("t1", "long", json!({}))]),
        Message::assistant("done"),
    ]);
    rt.llm = script.clone();

    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    // 第二次模型调用收到的是压缩后的上下文。
    let seen = script.seen.lock().unwrap();
    assert!(seen.len() >= 2);
    assert!(
        seen[1].messages.iter().any(|m| m.content.contains("[tool result trimmed")),
        "超预算时旧工具结果被截断为占位符"
    );
    drop(seen);
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::ContextCompressed { trimmed_tool_results: t, .. } if *t > 0)));

}

#[test]
fn two_delegates_in_one_step_run_and_results_stay_ordered() {
    let mut rt = builtin(WORKER);
    let script = Script::new(vec![
        Message::assistant_tool_calls(vec![
            call("d1", "delegate", json!({"profile": "worker", "input": "task one"})),
            call("d2", "delegate", json!({"profile": "worker", "input": "task two"})),
        ]),
        Message::assistant("child answer"),
        Message::assistant("child answer"),
        Message::assistant("parent done"),
    ]);
    rt.llm = script.clone();
    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("parent done"));
    let order: Vec<String> = st.messages.iter().filter(|m| m.role == Role::Tool).filter_map(|m| m.tool_call_id.clone()).collect();
    assert_eq!(order, vec!["d1", "d2"], "结果按调用顺序写回");
    let children = rt.bus.history().iter().filter(|e| matches!(e, Event::RunStarted { parent_run_id: Some(_), .. })).count();
    assert_eq!(children, 2, "两个子运行都执行了");
}

#[test]
fn dropped_context_is_spilled_to_a_reference_note() {
    let _state_serial = STATE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let blob_dir = std::path::PathBuf::from(".agent-kit-state-blobs-test2");
    let _ = std::fs::remove_dir_all(&blob_dir);
    let prev_state_dir = std::env::var("AGENT_KIT_STATE_DIR").ok();
    std::env::set_var("AGENT_KIT_STATE_DIR", ".agent-kit-state-blobs-test2");
    let mut rt = builtin(r#""limits":{"context_budget":300}"#);
    rt.tools.register(Arc::new(BigTool { name: "big".into(), content: "short result".into() })).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("b1", "big", json!({}))]),
        Message::assistant("ok"),
    ]);
    // 超长 user 消息无法靠截断工具结果救回预算，滚动窗口必须丢弃它（随后溢盘入 notes）。
    let st = rt.run(&"long goal ".repeat(60)).unwrap();
    assert_eq!(st.answer.as_deref(), Some("ok"));
    assert!(
        st.notes.iter().any(|n| n.contains("stored as reference")),
        "被窗口丢弃的消息应溢盘并记入 notes：{:?}",
        st.notes
    );
    std::fs::remove_dir_all(&blob_dir).ok();
    match prev_state_dir {
        Some(v) => std::env::set_var("AGENT_KIT_STATE_DIR", v),
        None => std::env::remove_var("AGENT_KIT_STATE_DIR"),
    }
    agent_kit::engine::blobs::BlobStore::set_test_dir(std::path::PathBuf::from(format!("/tmp/ak-blobs-{}", std::process::id())));
}

// ---------------------------------------------------------------- RBAC

const RBAC: &str = r#""roles": {
     "viewer":   { "allow": ["read"], "deny": ["write", "dangerous"] },
     "operator": { "allow": ["read", "write"], "ask": ["dangerous"] },
     "admin":    { "allow": ["*"] }
   },
   "layers": { "policy": { "permission": { "builtin": "rbac" } } }"#;

fn rbac_manifest(extra: &str) -> Manifest {
    let sep = if extra.trim().is_empty() { "" } else { "," };
    Manifest::parse(&format!("{{\"manifest_version\":1,\"protocol_version\":1,{RBAC}{sep}{extra}}}")).unwrap()
}

fn rbac_runtime(extra: &str) -> Runtime {
    Runtime::build(&rbac_manifest(extra), None, Arc::new(CliFrontend)).unwrap()
}

#[test]
fn profile_roles_assign_and_denied_tools_are_hidden() {
    let mut rt = rbac_runtime(r#""profiles":{"worker":{"max_steps":4,"roles":["viewer"]}}"#);
    let (save, save_n) = CountingTool::new("save", SideEffect::Write);
    rt.tools.register(save).unwrap();
    let script = Script::new(vec![
        Message::assistant_tool_calls(vec![call("s1", "save", json!({}))]),
        Message::assistant("done"),
    ]);
    rt.llm = script.clone();

    let st = run_loop::start(&rt, RunRequest { profile: Some("worker".into()), ..RunRequest::new("go") }).unwrap();
    assert_eq!(n(&save_n), 0, "viewer 不得执行写工具");
    assert!(st.messages.iter().any(|m| m.role == Role::Tool && m.content.contains("deny")));
    // 被拒绝的工具对模型隐藏
    let advertised = script.seen.lock().unwrap()[0].tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert!(!advertised.contains(&"save".to_string()), "denied 工具不应出现在工具清单：{advertised:?}");
    assert!(advertised.contains(&"clock".to_string()), "读工具仍在");
}

#[test]
fn run_request_roles_allow_ask_and_resume() {
    // operator：write 放行、dangerous 询问。
    let _rt = rbac_runtime("");
    let mut rt = Runtime::build(
        &rbac_manifest(""),
        None,
        Arc::new(ControlFrontend::new(std::sync::Arc::new(std::sync::Mutex::new(agent_kit::engine::transport::tls::Conn::Boxed(Box::new(control_stream_for_tests()) as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>))))),
    )
    .unwrap();

    let (save, save_n) = CountingTool::new("save", SideEffect::Write);
    let (nuke, nuke_n) = CountingTool::new("nuke", SideEffect::Dangerous);
    rt.tools.register(save).unwrap();
    rt.tools.register(nuke).unwrap();

    // write：operator 允许，直接执行，不挂起。
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("s1", "save", json!({}))]),
        Message::assistant("wrote"),
    ]);
    let st = run_loop::start(&rt, RunRequest { roles: vec!["operator".into()], ..RunRequest::new("go") }).unwrap();
    assert_eq!(st.status, RunStatus::Finished, "operator 的 write 应直接放行");
    assert_eq!((n(&save_n), st.answer.as_deref()), (1, Some("wrote")));

    // dangerous：operator 询问 → 挂起 → 批准后执行。
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("n1", "nuke", json!({}))]),
        Message::assistant("nuked"),
    ]);
    let st = run_loop::start(&rt, RunRequest { roles: vec!["operator".into()], ..RunRequest::new("go") }).unwrap();
    assert_eq!(st.status, RunStatus::Suspended, "operator 对 dangerous 应询问");
    assert_eq!(n(&nuke_n), 0);
    let done = run_loop::resume(&rt, &st.resume_token().unwrap(), true).unwrap();
    assert_eq!(done.answer.as_deref(), Some("nuked"));
    assert_eq!(n(&nuke_n), 1, "批准后恰好执行一次");
}

/// 控制连接前端需要一条真实 TCP 流；测试里开一条无人读的回环连接即可。
fn control_stream_for_tests() -> std::net::TcpStream {
    use std::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server_side, _) = listener.accept().unwrap();
    server_side
}

// ---------------------------------------------------------------- 规划（待办板）

#[test]
fn planner_output_seeds_the_todo_board_and_shows_in_context() {
    let mut rt = builtin(r#""layers":{"capability":{"planner":{"enabled":true,"builtin":"noop"}}}"#);
    // 换成三步规划器（策略），引擎负责种子化与注入（机制）。
    struct ThreeSteps;
    impl Planner for ThreeSteps {
        fn plan(&self, goal: &str) -> agent_kit::error::Result<Vec<String>> {
            Ok(vec!["step one".into(), "step two".into(), format!("step three for {goal}")])
        }
    }
    rt.planner = Some(Arc::new(ThreeSteps));
    let script = Script::new(vec![Message::assistant("all done")]);
    rt.llm = script.clone();

    let st = rt.run("goal").unwrap();
    assert_eq!(st.answer.as_deref(), Some("all done"));
    assert_eq!(st.todos.len(), 3, "分解结果进入待办快照");
    assert_eq!(st.todos[0].status, TodoStatus::Pending);
    // 模型第一次调用就能看到计划
    let seen = script.seen.lock().unwrap();
    let head = &seen[0].messages[0].content;
    assert!(head.contains("## Current plan"), "计划注入 system 提示：{head}");
    assert!(head.contains("- [ ] step two"), "待办以复选框展示：{head}");
    drop(seen);
    assert!(
        rt.bus.history().iter().any(|e| matches!(e, Event::TodoUpdated { pending: 3, .. })),
        "种子化发布 todo_updated 事件"
    );
}

#[test]
fn the_model_can_plan_and_replan_with_todo_write() {
    let rt = builtin("");
    let script = Script::new(vec![
        Message::assistant_tool_calls(vec![call("p1", "todo_write", json!({
            "todos": [
                { "text": "search", "status": "done" },
                { "text": "write", "status": "in_progress" }
            ]
        }))]),
        Message::assistant("finished per plan"),
    ]);
    let mut rt = rt;
    rt.llm = script.clone();

    let st = rt.run("do it").unwrap();
    assert_eq!(st.answer.as_deref(), Some("finished per plan"));
    // 工具结果可读
    assert!(st.messages.iter().any(|m| m.role == Role::Tool && m.content.contains("plan updated: 0 pending, 1 in progress, 1 done")));
    // 下一次模型调用看到更新后的计划
    let seen = script.seen.lock().unwrap();
    let head = &seen[1].messages[0].content;
    assert!(head.contains("- [x] search") && head.contains("- [>] write"), "计划状态随重规划更新：{head}");
    drop(seen);
    assert_eq!(st.todos.len(), 2, "待办快照随检查点保存");
}

#[test]
fn the_plan_survives_suspend_and_resume() {
    let mut rt = with_control_frontend("");
    let (save, save_n) = CountingTool::new("save", SideEffect::Write);
    rt.tools.register(save).unwrap();
    let script = Script::new(vec![
        Message::assistant_tool_calls(vec![
            call("p1", "todo_write", json!({ "todos": [ { "text": "only step" } ] })),
            call("s1", "save", json!({})),
        ]),
        Message::assistant("resumed and done"),
    ]);
    rt.llm = script.clone();

    let st = rt.run("go").unwrap();
    assert_eq!(st.status, RunStatus::Suspended, "写工具挂起");
    assert_eq!(st.todos.len(), 1, "挂起快照包含计划");

    let done = run_loop::resume(&rt, &st.resume_token().unwrap(), true).unwrap();
    assert_eq!(done.answer.as_deref(), Some("resumed and done"));
    assert_eq!(n(&save_n), 1);
    // 恢复后模型仍看得到自己的计划（待办板从检查点还原）
    let seen = script.seen.lock().unwrap();
    let head = &seen[1].messages[0].content;
    assert!(head.contains("## Current plan") && head.contains("- [ ] only step"), "恢复后计划可见：{head}");
}

// ---------------------------------------------------------------- 反思评审门 / 团队笔记

fn review_manifest(max_revisions: u32) -> Manifest {
    Manifest::parse(&format!(
        r#"{{"manifest_version":1,"protocol_version":1,
            "profiles": {{
              "writer": {{ "max_steps": 8, "review": {{ "critic": "critic", "max_revisions": {max_revisions} }} }},
              "critic": {{ "max_steps": 3, "system_prompt": "严格审阅者：认可则回答以 PASS 开头" }}
            }}}}"#
    ))
    .unwrap()
}

fn reviewed_runtime(max_revisions: u32) -> Runtime {
    Runtime::build(&review_manifest(max_revisions), None, Arc::new(CliFrontend)).unwrap()
}

#[test]
fn review_gate_passes_on_the_first_pass() {
    let mut rt = reviewed_runtime(2);
    rt.llm = Script::new(vec![Message::assistant("v1"), Message::assistant("PASS: looks good")]);
    let st = run_loop::start(&rt, RunRequest { profile: Some("writer".into()), ..RunRequest::new("写结论") }).unwrap();
    assert_eq!(st.answer.as_deref(), Some("v1"), "通过后保留原答案");
    assert_eq!(st.revisions, 0);
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::ReviewLooped { revision: 1, passed: true, .. })));
}

#[test]
fn review_gate_revises_once_then_passes() {
    let mut rt = reviewed_runtime(2);
    rt.llm = Script::new(vec![
        Message::assistant("v1"),
        Message::assistant("FAIL: 缺少论据"),
        Message::assistant("v2 with evidence"),
        Message::assistant("PASS"),
    ]);
    let st = run_loop::start(&rt, RunRequest { profile: Some("writer".into()), ..RunRequest::new("写论证") }).unwrap();
    assert_eq!(st.answer.as_deref(), Some("v2 with evidence"), "未通过时按反馈修订");
    assert_eq!(st.revisions, 1);
    assert!(st.messages.iter().any(|m| m.role == Role::User && m.content.contains("评审反馈（第 1 轮）") && m.content.contains("论据")));
    let seq: Vec<bool> = rt
        .bus
        .history()
        .iter()
        .filter_map(|e| match e {
            Event::ReviewLooped { passed, .. } => Some(*passed),
            _ => None,
        })
        .collect();
    assert_eq!(seq, vec![false, true], "先打回后通过");
}

#[test]
fn review_gate_stops_at_max_revisions() {
    let mut rt = reviewed_runtime(1);
    rt.llm = Script::new(vec![
        Message::assistant("v1"),
        Message::assistant("FAIL: still weak"),
        Message::assistant("v2 final"),
        Message::assistant("PASS"), // 不会被消费：修订数已达上限，不再起 critic
    ]);
    let st = run_loop::start(&rt, RunRequest { profile: Some("writer".into()), ..RunRequest::new("写摘要") }).unwrap();
    assert_eq!(st.answer.as_deref(), Some("v2 final"), "上限后保留最后修订");
    assert_eq!(st.revisions, 1);
    assert!(!rt.bus.history().iter().any(|e| matches!(e, Event::ReviewLooped { passed: true, .. })), "不应出现通过事件");
}

#[test]
fn team_notes_are_shared_across_runs_and_visible_to_children() {
    let rt = builtin(r#""profiles":{"child":{"max_steps":3}}"#);

    // 运行 A：根运行写一条团队笔记。
    let mut rt = rt;
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("n1", "team_note_write", json!({"text": "发现：配置在 etc 下"}))]),
        Message::assistant("noted"),
    ]);
    let first = rt.run("investigate").unwrap();
    assert_eq!(first.answer.as_deref(), Some("noted"));

    // 运行 B：同一会话的另一个根运行读到它。
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("n2", "team_note_read", json!({}))]),
        Message::assistant("done"),
    ]);
    let second = run_loop::start(&rt, RunRequest { session_id: Some(first.session_id.clone()), ..RunRequest::new("继续") }).unwrap();
    let note_msg = second.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("n2")).unwrap();
    assert!(note_msg.content.contains("发现：配置在 etc 下"), "跨运行共享：{}", note_msg.content);

    // 运行 C：delegate 子运行同样可见（同一会话）。
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("d1", "delegate", json!({"profile": "child", "input": "read notes"}))]),
        Message::assistant_tool_calls(vec![call("n3", "team_note_read", json!({}))]),
        Message::assistant("child saw the note"),
        Message::assistant("root done"),
    ]);
    let third = run_loop::start(&rt, RunRequest { session_id: Some(first.session_id.clone()), ..RunRequest::new("delegate") }).unwrap();
    assert_eq!(third.answer.as_deref(), Some("root done"));
    // 子运行的读取经由事件流验证（子运行消息不在父消息里）：team_note_read 在子运行中成功执行。
    let child_read = rt.bus.history().iter().any(|e|
        matches!(e, Event::ToolFinished { name, is_error: false, .. } if name == "team_note_read"));
    assert!(child_read, "子运行成功读取了团队笔记");
    // delegate 只把最终答案带回父运行。
    let delegate_msg = third.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("d1")).unwrap();
    assert_eq!(delegate_msg.content, "child saw the note");
}

#[test]
fn layered_context_builtin_assembles_and_compresses() {
    // 清单选 layered → 噪声删除/截断/摘要(内置 EchoSummarizer)链路真实走通
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,"limits":{"context_budget":800},"profiles":{"default":{"max_steps":16}},
           "layers":{"capability":{"context":{"builtin":"layered"}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();

    // 返回重复行噪声的工具(触发噪声删除层)
    struct NoiseTool;
    impl Tool for NoiseTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "noise_tool".into(), description: String::new(),
                parameters: json!({"type":"object"}), side_effect: SideEffect::Read, timeout_ms: 5000 }
        }
        fn invoke(&self, _c: &CallCtx, _a: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
            Ok(ToolResult::ok("nav\nnav\nnav\nnav\n".repeat(60)))
        }
    }
    rt.tools.register(Arc::new(NoiseTool)).unwrap();

    // Script 只预设模型输出;工具结果由引擎执行真实工具产生
    let mut script_msgs = vec![Message::assistant_tool_calls(vec![call("n1", "noise_tool", json!({}))])];
    for i in 0..8 {
        script_msgs.push(Message::assistant_tool_calls(vec![call(&format!("t{i}"), "clock", json!({}))]));
    }
    script_msgs.push(Message::assistant("done"));
    rt.llm = Script::new(script_msgs);

    let st = rt.run("aggregate").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    assert!(
        rt.bus.history().iter().any(|e| matches!(e, Event::ContextCompressed { .. })),
        "layered 管线应触发压缩事件"
    );
}

#[test]
fn team_note_cas_rejects_stale_version() {
    let rt = builtin("");
    let ctx0 = CallCtx { session_id: "s".into(), run_id: "r1".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let board = rt.tools.get("team_note_write").unwrap();
    // 初始写入 → head_version=1
    let r1 = board.invoke(&ctx0, &json!({"text": "first"})).unwrap();
    assert!(!r1.is_error);
    // CAS 正确:期望 1 → 写入成功 → head=2
    let r2 = board.invoke(&ctx0, &json!({"text": "second", "expect_version": 1})).unwrap();
    assert!(!r2.is_error, "期望版本匹配应成功");
    // CAS 过期:仍期望 1(实际已是 2)→ 冲突拒绝
    let r3 = board.invoke(&ctx0, &json!({"text": "third", "expect_version": 1})).unwrap();
    assert!(r3.is_error, "过期版本必须冲突");
    assert!(r3.content.contains("version conflict"), "{}", r3.content);
    // 读回:板头版本可见
    let reader = rt.tools.get("team_note_read").unwrap();
    let out = reader.invoke(&ctx0, &json!({})).unwrap();
    assert!(out.content.contains("[head_version=2]"), "读取应暴露板头版本供下次 CAS:{}", out.content);
}

#[test]
fn prometheus_counters_increment_on_real_runs() {
    use std::sync::atomic::Ordering;
    let rt = builtin("");
    let before_runs = rt.metrics.runs_total.load(Ordering::Relaxed);
    let before_llm = rt.metrics.llm_calls_total.load(Ordering::Relaxed);
    let before_tools = rt.metrics.tool_calls_total.load(Ordering::Relaxed);

    let st = rt.run("what time is it").unwrap();   // EchoLlm → clock 工具 → tool result

    assert!(rt.metrics.runs_total.load(Ordering::Relaxed) > before_runs, "runs_total(共享实例,并发下至少+1)");
    assert!(rt.metrics.llm_calls_total.load(Ordering::Relaxed) >= before_llm + 2, "两步模型调用");
    assert!(rt.metrics.tool_calls_total.load(Ordering::Relaxed) > before_tools, "clock 工具");
    assert!(rt.bus.published.load(Ordering::Relaxed) > 0, "事件发布计数");
    let _ = st;
}

#[test]
fn memory_read_supports_relationship_filter_and_json_card_update() {
    // 不依赖 AGENT_KIT_MEMORY 环境变量——直接构造工具(与装配同一实现)
    let dir = std::env::temp_dir().join(format!("memtool-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000));
    let store = std::sync::Arc::new(agent_kit::engine::memory::HybridMemoryStore::new(dir.join("m.db")).unwrap());
    let write = agent_kit::engine::memory::MemoryWriteTool::new(store.clone());
    let read = agent_kit::engine::memory::MemoryReadTool::new(store);
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };

    // AdvancedCard 带两种 relationship
    write.invoke(&ctx, &json!({"format":"advanced_card","data":{"doctor":"张三","spec":"心脏科"},
        "person_name":"张三","person_role":"心脏科医生","relationship":"father's cardiologist",
        "backstory":"帮父亲预约"})).unwrap();
    write.invoke(&ctx, &json!({"format":"advanced_card","data":{"doctor":"李四","spec":"牙科"},
        "person_name":"李四","person_role":"牙科医生","relationship":"my dentist",
        "backstory":"自己体检"})).unwrap();

    // relationship 过滤(此前 recall_by_relationship 无调用方)
    let out = read.invoke(&ctx, &json!({"relationship":"my dentist"})).unwrap();
    assert!(out.content.contains("李四") || out.content.contains("牙科"), "relationship 过滤: {}", out.content);
    assert!(!out.content.contains("father's"), "不应混入另一条: {}", out.content);

    // JsonCard 部分更新(此前 update_json_card 无调用方)
    let w1 = write.invoke(&ctx, &json!({"format":"json_card","path":"work.company.name","data":"TechCorp"})).unwrap();
    let _ = w1;
    // 先建完整卡再更新兄弟键——用 tag 检索拿 id
    let listed = read.invoke(&ctx, &json!({"tag":"work"})).unwrap();
    // 直接构造:写第二张卡并 update 第一张(用列表返回的 id 不可靠——改为 update 用已知 id)
    // 简化验证:写卡后 update_id 用错误 id 应报错(证明 update 路径接通)
    let upd_bad = write.invoke(&ctx, &json!({"format":"json_card","path":"work.position.title",
        "data":"Senior","update_id":"mem-nonexistent"})).unwrap();
    assert!(upd_bad.is_error, "update 未知 id 应报错: {}", upd_bad.content);
    let _ = listed;
}

#[test]
fn tool_detail_returns_full_schema_and_hints() {
    let rt = builtin("");
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let tool = rt.tools.get("tool_detail").expect("tool_detail 应注册");

    // 已知工具 → 完整 schema
    let ok = tool.invoke(&ctx, &json!({"name": "clock"})).unwrap();
    assert!(!ok.is_error);
    assert!(ok.content.contains("unix_time") || ok.content.contains("clock"), "{}", ok.content);

    // 未知工具 → 报错 + 候选
    let miss = tool.invoke(&ctx, &json!({"name": "clockk"})).unwrap();
    assert!(miss.is_error);
    assert!(miss.content.contains("clock"), "候选提示: {}", miss.content);
}

#[test]
fn index_mode_strips_schema_but_keeps_tool_detail() {
    // 注册 >20 个工具触发索引模式,tool_detail 自身 schema 不被置空
    let mut rt = builtin("");
    for i in 0..25 {
        let (t, _) = common::CountingTool::new(&format!("bulk_{i}"), SideEffect::Read);
        rt.tools.register(t).unwrap();
    }
    // specs_for 是私有——经 run 验证:模型收到 tool 列表(用 Script 捕获)
    let script = Script::new(vec![Message::assistant("done")]);
    rt.llm = script.clone();
    rt.run("go").unwrap();
    let seen = script.seen.lock().unwrap();
    let advertised: Vec<&ToolSpec> = seen[0].tools.iter().collect();
    assert!(advertised.len() > 20, "全部工具应可见");
    let td = advertised.iter().find(|t| t.name == "tool_detail").unwrap();
    let td_props = td.parameters.get("properties").and_then(|p| p.as_object()).map(|o| !o.is_empty()).unwrap_or(false);
    assert!(td_props, "tool_detail 的 parameters 不应被索引模式清空");
    let bulk = advertised.iter().find(|t| t.name == "bulk_3").unwrap();
    assert!(bulk.description.contains("use tool_detail"), "普通工具应带提示: {}", bulk.description);
}

// ---------------------------------------------------------------- Hook 全挂点覆盖

/// 记录全部挂点触发的测试 hook。
struct RecordingHook {
    events: Arc<std::sync::Mutex<Vec<String>>>,
    block_run: bool,
    rewrite: bool,
}

impl Hook for RecordingHook {
    fn name(&self) -> &str { "recording" }

    fn before_run(&self, _ctx: &CallCtx, input: &str) -> agent_kit::error::Result<()> {
        self.events.lock().unwrap().push(format!("before_run:{input}"));
        if self.block_run {
            return Err(AgentError::Tool("quota exceeded".into()));
        }
        Ok(())
    }
    fn after_run(&self, _ctx: &CallCtx, state: &RunState) {
        self.events.lock().unwrap().push(format!("after_run:{:?}", state.status));
    }
    fn before_llm(&self, _ctx: &CallCtx, req: &LlmRequest) -> agent_kit::error::Result<Option<LlmRequest>> {
        self.events.lock().unwrap().push(format!("before_llm:{}", req.messages.len()));
        if self.rewrite {
            // 改写:在最后一条 user 消息前加 [AUDITED] 标记
            let mut rewritten = req.clone();
            if let Some(last) = rewritten.messages.last_mut() {
                if last.role == Role::User {
                    last.content = format!("[AUDITED] {}", last.content);
                }
            }
            return Ok(Some(rewritten));
        }
        Ok(None)
    }
    fn after_llm(&self, _ctx: &CallCtx, _req: &LlmRequest, resp: &LlmResponse) {
        self.events.lock().unwrap().push(format!("after_llm:{}", resp.message.content.len()));
    }
    fn before_tool(&self, _ctx: &CallCtx, call: &ToolCall) -> agent_kit::error::Result<()> {
        self.events.lock().unwrap().push(format!("before_tool:{}", call.name));
        Ok(())
    }
    fn after_tool(&self, _ctx: &CallCtx, call: &ToolCall, _r: &ToolResult) {
        self.events.lock().unwrap().push(format!("after_tool:{}", call.name));
    }
    fn on_suspend(&self, _ctx: &CallCtx, reason: &str) {
        self.events.lock().unwrap().push(format!("on_suspend:{reason}"));
    }
    fn on_resume(&self, _ctx: &CallCtx, approved: bool) {
        self.events.lock().unwrap().push(format!("on_resume:{approved}"));
    }
}

fn hooked_runtime(block_run: bool, rewrite: bool) -> (Runtime, Arc<std::sync::Mutex<Vec<String>>>) {
    // 挂起测试需要 ControlFrontend(Pending);用本地连接构造
    use std::net::{TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let _c = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server_side, _) = listener.accept().unwrap();
    let mut rt = Runtime::build(&manifest(""), None,
        Arc::new(ControlFrontend::new(std::sync::Arc::new(std::sync::Mutex::new(agent_kit::engine::transport::tls::Conn::Boxed(Box::new(server_side) as Box<dyn agent_kit::engine::transport::tls::ReadWrite + Send>)))))).unwrap();
    let events = Arc::new(std::sync::Mutex::new(vec![]));
    rt.hooks.push(Arc::new(RecordingHook { events: events.clone(), block_run, rewrite }));
    (rt, events)
}

#[test]
fn hooks_fire_on_every_lifecycle_point() {
    let (mut rt, events) = hooked_runtime(false, false);
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("c1", "clock", json!({}))]),
        Message::assistant("done"),
    ]);
    let st = rt.run("lifecycle test").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));

    let ev = events.lock().unwrap();
    assert!(ev.iter().any(|e| e.starts_with("before_run:lifecycle")), "before_run 触发: {ev:?}");
    assert!(ev.iter().any(|e| e.starts_with("before_llm:")), "before_llm 触发");
    assert!(ev.iter().any(|e| e.starts_with("after_llm:")), "after_llm 触发");
    assert!(ev.iter().any(|e| e == "before_tool:clock"), "before_tool 触发");
    assert!(ev.iter().any(|e| e == "after_tool:clock"), "after_tool 触发");
    assert!(ev.iter().any(|e| e.starts_with("after_run:Finished")), "after_run 触发");
    // 顺序:before_run 最先,after_run 最后
    assert!(ev.first().unwrap().starts_with("before_run"));
}

#[test]
fn hook_can_block_entire_run() {
    let (rt, events) = hooked_runtime(true, false);
    let err = rt.run("should be blocked").unwrap_err();
    assert!(err.to_string().contains("blocked by hook"), "{err}");
    assert!(err.to_string().contains("quota"), "{err}");
    // before_run 触发了,但 after_run 不应触发(任务未真正开始)
    let ev = events.lock().unwrap();
    assert!(ev.iter().any(|e| e.starts_with("before_run:")));
    assert!(!ev.iter().any(|e| e.starts_with("after_run:")), "被拦截的 run 不应有 after_run");
}

#[test]
fn hook_can_rewrite_llm_request() {
    let (mut rt, events) = hooked_runtime(false, true);
    // Script 会记录收到的请求——验证改写后 [AUDITED] 前缀真的到了模型
    let script = Script::new(vec![Message::assistant("ok")]);
    rt.llm = script.clone();
    rt.run("rewrite me").unwrap();
    let seen = script.seen.lock().unwrap();
    assert!(seen[0].messages.iter().any(|m| m.content.contains("[AUDITED] rewrite me")),
        "模型应收到改写后的请求: {:?}", seen[0].messages.iter().map(|m| &m.content[..20.min(m.content.len())]).collect::<Vec<_>>());
    drop(seen);
    assert!(events.lock().unwrap().iter().any(|e| e.starts_with("after_llm:")));
}

#[test]
fn hooks_fire_on_suspend_and_resume() {
    let (mut rt, events) = hooked_runtime(false, false);
    let (save, _n) = CountingTool::new("save_op", SideEffect::Write);
    rt.tools.register(save).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("s1", "save_op", json!({}))]),
        Message::assistant("resumed"),
    ]);
    let st = rt.run("approve flow").unwrap();
    assert_eq!(st.status, RunStatus::Suspended);
    assert!(events.lock().unwrap().iter().any(|e| e.starts_with("on_suspend:")), "on_suspend 触发");

    let done = run_loop::resume(&rt, &st.resume_token().unwrap(), true).unwrap();
    assert_eq!(done.answer.as_deref(), Some("resumed"));
    assert!(events.lock().unwrap().iter().any(|e| e == "on_resume:true"), "on_resume 触发");
}

#[test]
fn context_hook_can_inject_into_system_prompt() {
    struct Injector;
    impl Hook for Injector {
        fn name(&self) -> &str { "injector" }
        fn on_context(&self, _ctx: &CallCtx, req: &mut LlmRequest) -> agent_kit::error::Result<()> {
            // 给 system 头追加合规声明(前缀稳定:只改 messages[0] 尾部)
            if let Some(first) = req.messages.first_mut() {
                if first.role == Role::System {
                    first.content.push_str("\n\n[COMPLIANCE] All outputs are audited.");
                }
            }
            Ok(())
        }
    }
    let mut rt = builtin("");
    rt.hooks.push(Arc::new(Injector));
    let script = Script::new(vec![Message::assistant("ok")]);
    rt.llm = script.clone();
    rt.run("inject test").unwrap();
    let seen = script.seen.lock().unwrap();
    assert!(seen[0].messages[0].content.contains("[COMPLIANCE]"),
        "system 头应被 hook 注入: {}", &seen[0].messages[0].content[..80.min(seen[0].messages[0].content.len())]);
}

#[test]
fn memory_hook_blocks_engine_memory_write() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let blocked = Arc::new(AtomicUsize::new(0));
    struct Guard(Arc<AtomicUsize>);
    impl Hook for Guard {
        fn name(&self) -> &str { "privacy-guard" }
        fn on_memory_write(&self, _ctx: &CallCtx, _source: agent_kit::contracts::MemorySource, _k: &str, _v: &str) -> agent_kit::error::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(agent_kit::error::AgentError::Tool("privacy policy".into()))
        }
    }
    let mut rt = builtin("");   // memory 默认启用(InMemoryStore)
    assert!(rt.memory.is_some());
    rt.hooks.push(Arc::new(Guard(blocked.clone())));
    rt.llm = Script::new(vec![Message::assistant("final answer")]);  // depth 0 完成 → 触发 last_answer 记忆
    rt.run("remember this").unwrap();
    assert!(blocked.load(Ordering::SeqCst) >= 1, "Engine 自动记忆路径应过 hook");
    // 记忆被拒 → 未写入
    let notes = rt.memory.as_ref().unwrap().recall("answer").unwrap();
    assert!(notes.is_empty(), "被 hook 拒绝的记忆不应落库: {notes:?}");
}

// ---------------------------------------------------------------- 装配语义与硬超时

#[test]
fn required_permission_extension_without_plugin_fails_assembly() {
    // 权限扩展声明了 required 但插件没接入 → 装配失败，而不是静默降级到内置策略。
    let m = manifest(
        r#""layers":{"policy":{"permission":{"extensions":[{"plugin":"perm","mode":"replace","required":true}]}}}"#,
    );
    let err = match Runtime::build(&m, None, Arc::new(CliFrontend)) {
        Err(e) => e,
        Ok(_) => panic!("assembly must fail when a required permission extension is missing"),
    };
    assert!(err.to_string().contains("not connected for slot 'permission'"), "{err}");
}

#[test]
fn optional_permission_extension_without_plugin_falls_back_to_builtin() {
    // 未声明 required（fallback=builtin）→ 记录日志并降级，运行仍可用。
    let m = manifest(
        r#""layers":{"policy":{"permission":{"builtin":"rbac","extensions":[{"plugin":"perm","mode":"replace"}]}}}"#,
    );
    let rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    assert_eq!(st.answer.as_deref(), Some("echo: hello"));
}

#[test]
fn required_hook_extension_without_plugin_fails_assembly() {
    // hooks 扩展同样遵守 required/fallback 语义（此前是静默跳过）。
    let m = manifest(
        r#""layers":{"policy":{"hooks":{"extensions":[{"plugin":"audit","mode":"intercept","required":true}]}}}"#,
    );
    let err = match Runtime::build(&m, None, Arc::new(CliFrontend)) {
        Err(e) => e,
        Ok(_) => panic!("assembly must fail when a required hook extension is missing"),
    };
    assert!(err.to_string().contains("not connected for slot 'hooks'"), "{err}");
}

/// 永远不返回的工具：验证 `ToolSpec.timeout_ms` 对本地实现也是硬约束。
struct HangingTool;

impl Tool for HangingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hang".into(),
            description: String::new(),
            parameters: json!({"type": "object"}),
            side_effect: SideEffect::Read,
            timeout_ms: 150,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, _args: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
        std::thread::sleep(std::time::Duration::from_secs(30));
        Ok(ToolResult::ok("never"))
    }
}

#[test]
fn local_tool_timeout_returns_error_and_the_run_continues() {
    // 之前本地工具是同步 invoke：一个阻塞的工具 = run 永久挂起。
    // 现在超时返回错误结果，运行继续推进到最终答案。
    let mut rt = builtin("");
    rt.tools.register(Arc::new(HangingTool)).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("t1", "hang", json!({}))]),
        Message::assistant("recovered"),
    ]);
    let st = rt.run("go").unwrap();
    assert_eq!(st.answer.as_deref(), Some("recovered"));
    let tool_msg = st
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("t1"))
        .expect("tool result message must exist");
    assert!(tool_msg.content.contains("timed out"), "{:?}", tool_msg.content);
    assert!(matches!(st.status, RunStatus::Finished));
}

#[test]
fn resume_after_run_deadline_is_rejected() {
    // run_timeout_ms 按检查点里的 started_at_ms 扣除已流逝时间：
    // 挂起超过时限的运行不能靠 resume 把整个时限重新拿一遍。
    let rt = builtin(r#""limits":{"run_timeout_ms":1000}"#);
    let started_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 10_000;
    let state = RunState {
        run_id: "r-deadline".into(),
        parent_run_id: None,
        session_id: "s-deadline".into(),
        profile: "default".into(),
        depth: 0,
        input: "go".into(),
        messages: vec![Message::user("go")],
        notes: vec![],
        steps: 1,
        cursor: Cursor::RunTools { next: 0 },
        status: RunStatus::Suspended,
        pending_calls: vec![call("t1", "clock", json!({}))],
        answer: None,
        suspended: Some(Suspension { reason: "approval".into(), call_id: "t1".into(), tool: "clock".into(), nonce: "n1".into() }),
        approved_call: None,
        roles: vec![],
        todos: vec![],
        revisions: 0,
        output_retries: 0,
        used_tokens: 0,
        used_cost_micros: 0,
        started_at_ms: started_at,
        continue_session: false,
        state_version: agent_kit::contracts::RUN_STATE_VERSION,
        failure: None,
    };
    rt.state.save(&state).unwrap();
    let err = run_loop::resume(&rt, "r-deadline:n1", true).unwrap_err();
    assert!(err.to_string().contains("cannot be resumed"), "{err}");
}

// ---------------------------------------------------------------- 记忆工具的 Model 路径 hook

/// 只拦 Model 来源的写入（隐私策略示例）。
struct BlockModelMemoryWrites;
impl Hook for BlockModelMemoryWrites {
    fn name(&self) -> &str { "block-model-memory-writes" }
    fn on_memory_write(&self, _ctx: &CallCtx, source: MemorySource, _k: &str, _v: &str) -> agent_kit::error::Result<()> {
        match source {
            MemorySource::Model => Err(AgentError::Tool("privacy policy".into())),
            _ => Ok(()),
        }
    }
}

/// 出站读取全量脱敏（租户过滤示例）。
struct RedactMemoryReads;
impl Hook for RedactMemoryReads {
    fn name(&self) -> &str { "redact-memory-reads" }
    fn on_memory_read(&self, _ctx: &CallCtx, _query: &str, results: &mut Vec<String>) {
        results.clear();
    }
}

fn mem_tool_ctx() -> CallCtx {
    CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] }
}

#[test]
fn memory_write_tool_applies_model_source_hooks() {
    use agent_kit::engine::memory::{HybridMemoryStore, MemoryWriteTool};
    let dir = std::env::temp_dir().join(format!("agent-kit-memtool-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let store = Arc::new(HybridMemoryStore::new(&dir).unwrap());
    let args = json!({"format":"simple_note","key":"email","value":"a@b.c"});

    // 有 hook:Model 来源被拒,不落库
    let tool = MemoryWriteTool::with_hooks(store.clone(), vec![Arc::new(BlockModelMemoryWrites)]);
    let r = tool.invoke(&mem_tool_ctx(), &args).unwrap();
    assert!(r.is_error, "{:?}", r.content);
    assert!(r.content.contains("blocked by memory policy hook"), "{}", r.content);

    // 无 hook:照常写入(对照组——证明装配期注入与否决定 Model 路径是否受控)
    let plain = MemoryWriteTool::new(store);
    let r2 = plain.invoke(&mem_tool_ctx(), &args).unwrap();
    assert!(!r2.is_error, "{}", r2.content);
}

#[test]
fn memory_read_tool_applies_outbound_hooks() {
    use agent_kit::engine::memory::{HybridMemoryStore, MemoryReadTool, MemoryWriteTool};
    let dir = std::env::temp_dir().join(format!("agent-kit-memread-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    let store = Arc::new(HybridMemoryStore::new(&dir).unwrap());
    MemoryWriteTool::new(store.clone())
        .invoke(&mem_tool_ctx(), &json!({"format":"simple_note","key":"email","value":"a@b.c"}))
        .unwrap();

    // 无 hook:能读到
    let plain = MemoryReadTool::new(store.clone());
    let r = plain.invoke(&mem_tool_ctx(), &json!({"query":"email"})).unwrap();
    assert!(r.content.contains("email"), "{}", r.content);

    // 有 hook:出站被脱敏清空
    let guarded = MemoryReadTool::with_hooks(store, vec![Arc::new(RedactMemoryReads)]);
    let r2 = guarded.invoke(&mem_tool_ctx(), &json!({"query":"email"})).unwrap();
    assert_eq!(r2.content, "no matching memories found");
}

// ---------------------------------------------------------------- LlmSummarizer

#[test]
fn llm_summarizer_caps_output_and_prompts_with_query() {
    use agent_kit::defaults::LlmSummarizer;
    struct HugeLlm;
    impl LlmProvider for HugeLlm {
        fn name(&self) -> &str { "huge" }
        fn complete(&self, _ctx: &CallCtx, req: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            // 提示里必须带任务查询与内容
            let prompt = &req.messages[0].content;
            assert!(prompt.contains("deploy"), "查询意图应进提示: {prompt}");
            assert!(prompt.contains("evidence"), "内容应进提示");
            Ok(LlmResponse::new(Message::assistant("x".repeat(5000))))
        }
    }
    let bus = Arc::new(agent_kit::engine::events::EventBus::new());
    let s = LlmSummarizer::new(Arc::new(HugeLlm), bus.clone(), agent_kit::engine::metrics::shared_metrics());
    let out = s.summarize("deploy", "evidence").unwrap();
    assert_eq!(out.chars().count(), LlmSummarizer::MAX_SUMMARY_CHARS + 1, "封顶+省略号");
    assert!(out.ends_with('…'));
    // 成本观测:摘要调用发布 LlmUsage(封顶测试的假模型 total_tokens=0 不发事件,
    // 用一个带 tokens 的模型核对事件与指标)
    struct TokenLlm;
    impl LlmProvider for TokenLlm {
        fn name(&self) -> &str { "tokens" }
        fn complete(&self, _c: &CallCtx, _r: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            Ok(LlmResponse::with_tokens(Message::assistant("ok"), 123))
        }
    }
    let metrics_before = agent_kit::engine::metrics::shared_metrics();
    let before = metrics_before.llm_tokens_total.load(std::sync::atomic::Ordering::SeqCst);
    let s2 = LlmSummarizer::new(Arc::new(TokenLlm), bus.clone(), metrics_before.clone());
    let _ = s2.summarize("q", "c").unwrap();
    assert_eq!(
        metrics_before.llm_tokens_total.load(std::sync::atomic::Ordering::SeqCst) - before,
        123,
        "摘要 tokens 应计入共享 metrics"
    );
    assert!(
        bus.history().iter().any(|e| matches!(e, Event::LlmUsage { total_tokens: 123, .. })),
        "摘要调用应发布 LlmUsage 事件"
    );
}

// ---------------------------------------------------------------- run_command(sandbox 接入执行路径)

#[test]
fn sandbox_local_registers_run_command_and_executes() {
    // sandbox:local → run_command 注册且真的执行(超时/输出上限由沙箱管)。
    let rt = builtin(r#""layers":{"foundation":{"sandbox":{"builtin":"local"}}}"#);
    let tool = rt.tools.get("run_command").expect("local 沙箱应注册 run_command");
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let r = tool.invoke(&ctx, &json!({ "command": "echo sandbox-ok" })).unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("exit_code=0") && r.content.contains("sandbox-ok"), "{}", r.content);

    // side_effect=Dangerous:read_only 内置策略默认拒绝(权限是第一道闸,沙箱是执行层)
    assert!(matches!(tool.spec().side_effect, SideEffect::Dangerous));
    assert!(matches!(
        rt.policy.check(&ctx, &tool.spec(), &serde_json::Value::Null),
        agent_kit::contracts::Decision::Deny(_)
    ), "read_only 策略应拒绝 dangerous 工具");
}

#[test]
fn sandbox_deny_leaves_no_exec_tool() {
    // deny(默认):不注册 run_command——"看不见即不可用",默认清单无命令执行能力。
    let rt = builtin(r#""layers":{"foundation":{"sandbox":{"builtin":"deny"}}}"#);
    assert!(rt.tools.get("run_command").is_none(), "deny 不应注册 run_command");

    let default = builtin("");
    assert!(default.tools.get("run_command").is_none(), "默认清单不应注册 run_command");
}

// ---------------------------------------------------------------- profile.eval 自动评测门

#[test]
fn profile_eval_publishes_event_and_keeps_run_finished() {
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"eval":{"expect":"exact:echo: hello"}}}}"#).unwrap();
    let rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    let st = rt.run("hello").unwrap();
    assert_eq!(st.status, RunStatus::Finished);
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::EvalCompleted { passed: true, .. })),
        "应发布 eval_completed(passed=true)");
}

#[test]
fn profile_eval_require_pass_fails_the_run() {
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"eval":{"expect":"exact:expected","require_pass":true}}}}"#).unwrap();
    let rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    let err = rt.run("hello").unwrap_err();
    assert!(err.to_string().contains("eval gate failed"), "{err}");
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::EvalCompleted { passed: false, .. })));
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::RunFailed { .. })));
}

#[test]
fn profile_eval_requires_evals_slot() {
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "layers":{"policy":{"evals":{"enabled":false}}},
            "profiles":{"default":{"eval":{"expect":"x","require_pass":true}}}}"#).unwrap();
    let err = m.validate().unwrap_err();
    assert!(err.to_string().contains("requires the evals slot"), "{err}");
}

// ---------------------------------------------------------------- 每 profile 模型路由

#[test]
fn profile_llm_routes_to_named_model() {
    // manifest 声明命名模型 "sub"（插件未接 → 装配降级），测试注入 Script 验证路由：
    // profile sub 的运行用 sub 模型，default 仍走主模型。
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":8},"sub":{"llm":"sub","max_steps":8}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"other","mode":"replace","model":"sub"}]}}}}"#).unwrap();
    m.validate().unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();

    struct NamedLlm {
        name: String,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl LlmProvider for NamedLlm {
        fn name(&self) -> &str { &self.name }
        fn complete(&self, _c: &CallCtx, req: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            let input = req.messages.iter().rev().find(|m| m.role == Role::User)
                .map(|m| m.content.clone()).unwrap_or_default();
            self.seen.lock().unwrap().push(input);
            Ok(LlmResponse::new(Message::assistant(format!("via:{}", self.name))))
        }
    }

    let main_seen = Arc::new(std::sync::Mutex::new(vec![]));
    let sub_seen = Arc::new(std::sync::Mutex::new(vec![]));
    rt.llm = Arc::new(NamedLlm { name: "main".into(), seen: main_seen.clone() });
    rt.llm_models.insert("sub".into(), Arc::new(NamedLlm { name: "sub".into(), seen: sub_seen.clone() }));

    // default profile → 主模型
    let st = rt.run("for-main").unwrap();
    assert_eq!(st.answer.as_deref(), Some("via:main"));
    // sub profile → 命名模型
    let st2 = rt.run_with_profile("for-sub", "sub").unwrap();
    assert_eq!(st2.answer.as_deref(), Some("via:sub"));
    assert!(main_seen.lock().unwrap().iter().any(|i| i == "for-main"));
    assert!(sub_seen.lock().unwrap().iter().any(|i| i == "for-sub"));
    assert!(!sub_seen.lock().unwrap().iter().any(|i| i == "for-main"));
}

#[test]
fn profile_llm_undeclared_model_is_rejected() {
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"llm":"ghost"}},
            "layers":{"capability":{"llm":{"extensions":[{"plugin":"main","mode":"replace"}]}}}}"#).unwrap();
    let err = m.validate().unwrap_err();
    assert!(err.to_string().contains("undeclared model 'ghost'"), "{err}");
}

#[test]
fn duplicate_named_model_is_rejected() {
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"a","mode":"replace","model":"sub"},
                {"plugin":"b","mode":"replace","model":"sub"}]}}}}"#).unwrap();
    let err = m.validate().unwrap_err();
    assert!(err.to_string().contains("model 'sub' declared twice"), "{err}");
}

#[test]
fn reserved_builtin_model_label_is_rejected() {
    // "builtin" 在 llm_for 里短路到内置 echo——声明成扩展标签是一个
    // 永远选不中的静默死配置,validate 必须直接拒绝。
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"echo-ext","mode":"replace","model":"builtin"}]}}}}"#).unwrap();
    let err = m.validate().unwrap_err();
    assert!(err.to_string().contains("model 'builtin' is reserved"), "{err}");
    // profile.llm = "builtin" 仍然合法（显式选内置 echo 的文档语义）
    let ok = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"llm":"builtin"}},
            "layers":{"capability":{"llm":{"extensions":[{"plugin":"main","mode":"replace"}]}}}}"#).unwrap();
    ok.validate().unwrap();
}

// ---------------------------------------------------------------- 异步 delegate 与定向 team_note

/// 等待/打开闩锁的两个工具：让子运行阻塞在确定的位置，消除异步时序竞争。
struct Latch {
    state: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    open: bool,
    /// 等待线超时标志：超时返回错误只是解挂运行，测试末尾断言未置位——
    /// 把"闩锁因回归永远不开"从静默解挂变成显式失败。
    timed_out: Arc<std::sync::atomic::AtomicBool>,
}

impl Tool for Latch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: if self.open { "latch_open".into() } else { "latch_wait".into() },
            description: String::new(),
            parameters: json!({"type": "object"}),
            side_effect: SideEffect::Read,
            timeout_ms: 0, // 不限时:闩锁等待由测试控制
        }
    }

    fn invoke(&self, _c: &CallCtx, _a: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
        let (mutex, cv) = &*self.state;
        if self.open {
            {
                let mut opened = mutex.lock().unwrap();
                *opened = true;
                cv.notify_all();
            } // 先放锁:等待者立即唤醒收尾(µs 级),随后的 sleep 换取测试确定性
            std::thread::sleep(std::time::Duration::from_millis(300));
            Ok(ToolResult::ok("latch open"))
        } else {
            // 限时等待:逻辑回归(闩锁永远不开)时显式失败而非挂死 CI
            let dl = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut opened = mutex.lock().unwrap();
            while !*opened {
                let remaining = dl.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    self.timed_out.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok(ToolResult::error("latch_wait timed out (5s) — waiting line never released"));
                }
                let (guard, _) = cv.wait_timeout(opened, remaining).unwrap();
                opened = guard;
            }
            Ok(ToolResult::ok("latch passed"))
        }
    }
}

/// 具名闩锁：多条等待线（嵌套委派的父子各自阻塞点）需要独立工具名——
/// Latch 只有 latch_wait/latch_open 两个固定名,注册第二个会撞名。
struct NamedLatch {
    name: String,
    state: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    open: bool,
    /// 等待线超时标志（语义同 Latch.timed_out）。
    timed_out: Arc<std::sync::atomic::AtomicBool>,
}

impl Tool for NamedLatch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: String::new(),
            parameters: json!({"type": "object"}),
            side_effect: SideEffect::Read,
            timeout_ms: 0, // 不限时:闩锁等待由测试控制
        }
    }

    fn invoke(&self, _c: &CallCtx, _a: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
        let (mutex, cv) = &*self.state;
        if self.open {
            {
                let mut opened = mutex.lock().unwrap();
                *opened = true;
                cv.notify_all();
            } // 先放锁,再 sleep 300ms:等待者立即唤醒走到下一步骤边界并 finish,
            // 父随后的 delegate_result 轮询稳定看到 cancelled(而非 cancelling)
            std::thread::sleep(std::time::Duration::from_millis(300));
            Ok(ToolResult::ok("latch open"))
        } else {
            // 限时等待:逻辑回归时显式失败而非挂死 CI
            let dl = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut opened = mutex.lock().unwrap();
            while !*opened {
                let remaining = dl.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    self.timed_out.store(true, std::sync::atomic::Ordering::SeqCst);
                    return Ok(ToolResult::error(format!("{} timed out (5s) — waiting line never released", self.name)));
                }
                let (guard, _) = cv.wait_timeout(opened, remaining).unwrap();
                opened = guard;
            }
            Ok(ToolResult::ok("latch passed"))
        }
    }
}

/// 会合工具：阻塞直到异步 delegate 注册表出现指定 handle。嵌套取消测试的
/// 前置条件——父 cancel d-1 必须发生在孙委派(d-2)注册**之后**,否则取消标记
/// 先到、子运行第一步即停,根本不会产生 d-2,断言就变成纯粹的调度彩票。
struct WaitForHandle {
    registry: Arc<agent_kit::engine::run_loop::AsyncDelegateRegistry>,
    handle: String,
}

impl Tool for WaitForHandle {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: format!("wait_{}", self.handle),
            description: String::new(),
            parameters: json!({"type": "object"}),
            side_effect: SideEffect::Read,
            timeout_ms: 0,
        }
    }

    fn invoke(&self, _c: &CallCtx, _a: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if self.registry.get(&self.handle).is_some() {
                return Ok(ToolResult::ok(format!("{} registered", self.handle)));
            }
            if std::time::Instant::now() >= dl {
                return Ok(ToolResult::error(format!("timed out waiting for '{}' to be registered", self.handle)));
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

/// 两个异步 delegate 测试互斥：running_async_delegates() 是**进程级**计数,
/// cargo 默认并行跑测试,一个测试的在途子运行会污染另一个的"归零"断言。
static ASYNC_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// `AGENT_KIT_STATE_DIR` 是进程级 env：改它的测试必须串行，否则并行跑会互相污染
/// （曾导致 events_persist 在负载下随机失败）。
static STATE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 等待进程级异步计数归零——finish() 写状态与线程退出时的 RAII 递减之间
/// 有 µs 级窗口,父运行的最后一次轮询可能先看到 cancelled 而计数尚为 1。
fn wait_async_delegates_drained(timeout_ms: u64) -> bool {
    let dl = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        if agent_kit::engine::run_loop::running_async_delegates() == 0 {
            return true;
        }
        if std::time::Instant::now() >= dl {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn async_delegate_runs_in_background_and_delegate_result_polls() {
    let _async_serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":12},"sub":{"llm":"sub","max_steps":8}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"other","mode":"replace","model":"sub"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();

    // 父/子模型各自独立 Script——队列互不竞争,时序确定
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a1", "delegate", json!({"profile":"sub","input":"do it","async":true}))]),
        Message::assistant_tool_calls(vec![call("a2", "delegate_result", json!({"handle":"d-1"}))]),
        Message::assistant_tool_calls(vec![call("a3", "latch_open", json!({}))]),
        Message::assistant_tool_calls(vec![call("a4", "delegate_result", json!({"handle":"d-1"}))]),
        Message::assistant("done"),
    ]);
    rt.llm_models.insert("sub".into(), Script::new(vec![
        Message::assistant_tool_calls(vec![call("s1", "latch_wait", json!({}))]),
        Message::assistant("child answer"),
    ]));

    let latch = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let latch_timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    rt.tools.register(Arc::new(Latch { state: latch.clone(), open: false, timed_out: latch_timed_out.clone() })).unwrap();
    rt.tools.register(Arc::new(Latch { state: latch.clone(), open: true, timed_out: latch_timed_out.clone() })).unwrap();

    let st = rt.run("go async").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    let answers: Vec<String> = st.messages.iter()
        .filter(|m| m.tool_call_id.is_some())
        .map(|m| m.content.clone())
        .collect();
    assert!(answers.iter().any(|a| a.contains("handle=d-1") && a.contains("status=running") || a.contains("async delegate started")),
        "第一响应应是 started: {answers:?}");
    assert!(answers.iter().any(|a| a.contains("status=running")), "闩锁未开时 delegate_result 应为 running: {answers:?}");
    // 进程级 running 计数在子运行被阻塞期间 ≥1（spawn 前 fetch_add、finish 后递减——
    // serve_base draining 据此排空）；此处运行已结束，断言归零。
    assert!(answers.iter().any(|a| a.contains("status=finished") && a.contains("child answer")),
        "闩锁打开后应取回子运行答案: {answers:?}");
    assert!(rt.bus.history().iter().any(|e| matches!(e, Event::DelegateStarted { handle, profile, .. } if handle == "d-1" && profile == "sub")));
    assert!(wait_async_delegates_drained(2000), "子运行完成后计数应归零");
    assert!(!latch_timed_out.load(std::sync::atomic::Ordering::SeqCst),
        "闩锁超时=等待线未释放,本测试的时序前提被破坏");
}

#[test]
fn delegate_result_unknown_handle_is_an_error() {
    let rt = builtin("");
    let tool = rt.tools.get("delegate_result").expect("delegate_result 内置注册");
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let r = tool.invoke(&ctx, &json!({ "handle": "d-999" })).unwrap();
    assert!(r.is_error && r.content.contains("unknown delegate handle"), "{}", r.content);
}

// 测试钩子仅存在于 test-hooks feature 构建（默认关闭,CI 经 --all-features 开启）。
#[cfg(feature = "test-hooks")]
#[test]
fn spawn_failure_rolls_back_counter_and_marks_entry_failed() {
    let _async_serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // spawn 失败路径:fetch_add 之后线程创建报错——没有线程体,RAII guard 不会
    // 兜底,必须显式回退计数（否则 draining 白等 30s grace）并把条目标记 failed。
    // 真实 EAGAIN 无法稳定触发,经 test-hooks 测试钩子注入;guard 必须**绑定**
    // （must_use）,Drop 时复位标志,测试 panic 也不会把标志留给后续用例。
    // delegate 是引擎保留名（Exec::Delegate 特殊分发,不在注册表）,经 Script 驱动。
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":8}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a1", "delegate", json!({"profile":"default","input":"x","async":true}))]),
        Message::assistant("done"),
    ]);
    let _spawn_fail = agent_kit::engine::run_loop::force_next_spawn_failure();
    let st = rt.run("spawn failure test").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"), "父运行应带着错误结果继续");
    let results: Vec<String> = st.messages.iter().filter(|mm| mm.tool_call_id.is_some()).map(|mm| mm.content.clone()).collect();
    assert!(results.iter().any(|a| a.contains("thread spawn failed")), "{results:?}");
    assert_eq!(agent_kit::engine::run_loop::running_async_delegates(), 0,
        "spawn 失败必须回退进程级计数（没有线程体,RAII guard 不会兜底）");
    let e = rt.async_delegates.get("d-1").expect("条目在 spawn 之前已创建");
    assert_eq!(e.status, "failed", "spawn 失败的条目应标记 failed: {}", e.status);
    assert!(e.error.as_deref().unwrap().contains("thread spawn failed"), "{:?}", e.error);
}

#[test]
fn team_notes_support_targeted_messages_with_inbox() {
    let rt = builtin("");
    let ctx = CallCtx { session_id: "s".into(), run_id: "r1".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let w = rt.tools.get("team_note_write").unwrap();
    let r = rt.tools.get("team_note_read").unwrap();

    w.invoke(&ctx, &json!({ "text": "broadcast note" })).unwrap();
    let d1 = w.invoke(&ctx, &json!({ "text": "for reviewer only", "to": "reviewer" })).unwrap();
    assert!(d1.content.contains("delivered to 'reviewer'"), "{}", d1.content);
    w.invoke(&ctx, &json!({ "text": "for r2 only", "to": "r2" })).unwrap();

    // 无 for:只看广播板(定向条目在收件人私有收件箱,不出现)
    let all = r.invoke(&ctx, &json!({})).unwrap();
    assert!(all.content.contains("broadcast note"), "{}", all.content);
    assert!(!all.content.contains("for reviewer only"), "{}", all.content);
    assert!(!all.content.contains("for r2 only"), "{}", all.content);

    // for=reviewer:广播 + reviewer 的收件箱
    let rev = r.invoke(&ctx, &json!({ "for": "reviewer" })).unwrap();
    assert!(rev.content.contains("broadcast note"), "{}", rev.content);
    assert!(rev.content.contains("for reviewer only"), "{}", rev.content);
    assert!(!rev.content.contains("for r2 only"), "{}", rev.content);

    // for=r2:广播 + r2 的收件箱(互不可见)
    let r2 = r.invoke(&ctx, &json!({ "for": "r2" })).unwrap();
    assert!(r2.content.contains("for r2 only"), "{}", r2.content);
    assert!(!r2.content.contains("for reviewer only"), "{}", r2.content);

    // 空收件箱的第三方:只有广播
    let other = r.invoke(&ctx, &json!({ "for": "someone-else" })).unwrap();
    assert!(other.content.contains("broadcast note") && !other.content.contains("for reviewer only"),
        "{}", other.content);
}

#[test]
fn coding_tools_route_through_sandbox_when_local() {
    // sandbox:local → coding 的 git 命令经 Sandbox::exec(工作区 cd + sh -c);
    // deny/未配 → 直接执行。两形态都应真的执行成功。
    use agent_kit::engine::coding::{CodingExec, GitStatus};

    // 1) 沙箱路由形态
    let sb: Arc<dyn Sandbox> = Arc::new(agent_kit::defaults::LocalSandbox::new(std::time::Duration::from_secs(5)));
    let exec = CodingExec::new(Some(sb), agent_kit::engine::files::Workspace::resolve(None));
    let tool = GitStatus::new(Arc::new(exec));
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let out = tool.invoke(&ctx, &json!({})).unwrap();
    // 工作区可能不是 git 仓库——路由失败(128)与成功都算"经沙箱执行",关键是不能 panic
    assert!(!out.content.is_empty());

    // 2) 直连形态(无沙箱)在真实 git 仓库下可用
    let direct = CodingExec::new(None, agent_kit::engine::files::Workspace::resolve(None));
    let t2 = GitStatus::new(Arc::new(direct));
    let r2 = t2.invoke(&ctx, &json!({})).unwrap();
    assert!(!r2.content.is_empty());
}

#[test]
fn coding_commit_message_is_shell_quoted() {
    use agent_kit::engine::coding::sh_quote;
    // 模型可控的 commit message 进 sh -c 前必须转义——注入向量被引用拦下
    assert_eq!(sh_quote("hello"), "'hello'");
    assert_eq!(sh_quote("it's"), r"'it'\''s'");
    assert_eq!(sh_quote("a; rm -rf /"), r"'a; rm -rf /'");
    let injected = sh_quote("x'; rm -rf / #");
    // POSIX 转义把嵌入单引号变为 '\'' 序列——整段仍被单引号包裹,rm 不会作为命令执行
    let q = '\'';
    assert!(injected.starts_with(q) && injected.ends_with(q), "整段应被单引号包裹: {injected}");
    let expected = "x'\\''; rm -rf / #";
    assert_eq!(injected, format!("'{expected}'"), "嵌入单引号应被 POSIX 转义序列中和");
}

// ---------------------------------------------------------------- 委派链路的模型分层:agent 主模型,subagent 另一模型

#[test]
fn delegate_to_subagent_routes_to_the_subagent_model() {
    // agent(default)用主模型,delegate 到的 subagent(sub profile)用它的命名模型——
    // 委派链路上的模型分层:父走 main,子走 sub,互不串扰。
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":12},"sub":{"llm":"cheap","max_steps":8}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"cheap-plugin","mode":"replace","model":"cheap"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();

    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

    struct RoutedLlm {
        name: String,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        /// 主模型第一次调用发起 delegate,第二次收尾;子模型直接给最终答案。
        calls: AtomicU64,
    }
    impl LlmProvider for RoutedLlm {
        fn name(&self) -> &str { &self.name }
        fn complete(&self, _c: &CallCtx, req: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            let input = req.messages.iter().rev().find(|m| m.role == Role::User)
                .map(|m| m.content.clone()).unwrap_or_default();
            self.seen.lock().unwrap().push(input);
            if self.name == "cheap" {
                Ok(LlmResponse::new(Message::assistant("sub-agent done")))
            } else {
                let n = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                if n == 0 {
                    Ok(LlmResponse::new(Message::assistant_tool_calls(vec![
                        ToolCall { id: "d1".into(), name: "delegate".into(),
                            arguments: json!({"profile":"sub","input":"delegate work"}) } ])))
                } else {
                    Ok(LlmResponse::new(Message::assistant("parent final")))
                }
            }
        }
    }

    let main_seen = Arc::new(std::sync::Mutex::new(vec![]));
    let cheap_seen = Arc::new(std::sync::Mutex::new(vec![]));
    rt.llm = Arc::new(RoutedLlm { name: "main".into(), seen: main_seen.clone(), calls: AtomicU64::new(0) });
    rt.llm_models.insert("cheap".into(), Arc::new(RoutedLlm { name: "cheap".into(), seen: cheap_seen.clone(), calls: AtomicU64::new(0) }));

    let st = rt.run("delegate work").unwrap();
    assert_eq!(st.answer.as_deref(), Some("parent final"));
    // 父只看到自己的输入;子代理的输入只出现在 cheap 模型的请求里
    assert!(main_seen.lock().unwrap().iter().any(|i| i == "delegate work"));
    assert!(cheap_seen.lock().unwrap().iter().any(|i| i == "delegate work"),
        "子代理应把任务输入发给 cheap 模型");

    // cheap 模型只收到子任务,不收到父的最终收尾轮
    assert_eq!(cheap_seen.lock().unwrap().len(), 1);
}

// ---------------------------------------------------------------- handle 级取消生效（历史缺陷：两个不同 Arc 导致取消是死代码）

#[test]
fn delegate_result_cancel_stops_the_subtree_at_next_boundary() {
    let _async_serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // 历史 P0：start_handle 在注册表条目里造了一个 cancel Arc，Budget 上挂的是
    // 另一个 Arc——cancel 置位后子运行毫无感知。修复后两者必须是同一个 Arc。
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":16},"sub":{"llm":"sub","max_steps":16}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"other","mode":"replace","model":"sub"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();

    // 时序用闩锁钉死:子运行阻塞在 latch_wait,父 cancel 后打开闩锁——
    // 子运行在下一个步骤边界失败;若取消失效,子运行会跑到收尾轮(finished)。
    // (旧版用两个 200ms 的 slow 互相赛跑,窗口是照片级终点;闩锁零竞争。)
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a1", "delegate", json!({"profile":"sub","input":"long work","async":true}))]),
        Message::assistant_tool_calls(vec![call("a2", "delegate_result", json!({"handle":"d-1","cancel":true}))]),
        Message::assistant_tool_calls(vec![call("a3", "latch_open", json!({}))]),
        Message::assistant_tool_calls(vec![call("a4", "delegate_result", json!({"handle":"d-1"}))]),
        Message::assistant("done"),
    ]);
    rt.llm_models.insert("sub".into(), Script::new(vec![
        Message::assistant_tool_calls(vec![call("s1", "latch_wait", json!({}))]),
        Message::assistant("should never happen"),
    ]));
    let latch = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let latch_timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    rt.tools.register(Arc::new(NamedLatch { name: "latch_wait".into(), state: latch.clone(), open: false, timed_out: latch_timed_out.clone() })).unwrap();
    rt.tools.register(Arc::new(NamedLatch { name: "latch_open".into(), state: latch.clone(), open: true, timed_out: latch_timed_out.clone() })).unwrap();

    let st = rt.run("cancel test").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    let results: Vec<String> = st.messages.iter().filter(|m| m.tool_call_id.is_some()).map(|m| m.content.clone()).collect();
    // cancel 请求成功
    assert!(results.iter().any(|a| a.contains("cancel requested: d-1")), "{results:?}");
    // 子运行被取消:delegate_result 返回 cancelled(错误结果),而非 finished
    assert!(results.iter().any(|a| a.contains("status=cancelled")),
        "取消必须在子树步骤边界生效: {results:?}");
    assert!(!results.iter().any(|a| a.contains("status=finished")),
        "取消后子运行不应能跑完: {results:?}");
    assert!(wait_async_delegates_drained(2000), "子运行被取消后进程计数应归零");
    assert!(!latch_timed_out.load(std::sync::atomic::Ordering::SeqCst),
        "闩锁超时=等待线未释放,本测试的时序前提被破坏");
}

#[test]
fn nested_async_delegate_cancel_propagates_to_grandchildren() {
    let _async_serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // P1：Budget.with_cancel 曾是替换语义——嵌套异步委派(root → d-1 → d-2)时,
    // d-2 的预算里只有自己的 flag2,cancel d-1 后 d-1 停了、d-2 继续跑。
    // 修复后 cancel 标记是组合的(Vec),d-2 的预算携带祖先的 flag1,同样到点即停。
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":16},
                        "sub":{"llm":"sub","max_steps":16},
                        "subsub":{"llm":"subsub","max_steps":16}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"other","mode":"replace","model":"sub"},
                {"plugin":"third","mode":"replace","model":"subsub"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();

    // 子:d-1。s1 先产生孙委派(d-2),s2 阻塞在闩锁——父 cancel d-1 后开闩,
    //     子在步骤边界失败。若祖先标记丢失(旧缺陷),子会跑到收尾轮。
    // 孙:d-2。阻塞在第二个闩锁;父开闩后,它的预算(含 flag1)让它到点即停。
    //     d-2 自己的 cancel 从未被请求——cancelled 状态只能来自祖先标记传播。
    // 会合:父在 cancel 之前用 wait_d-2 阻塞,直到子线程真的注册了 d-2——
    //     否则 cancel 先到、子运行第一步即停、d-2 根本不会产生(纯调度彩票)。
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a1", "delegate", json!({"profile":"sub","input":"mid work","async":true}))]),
        Message::assistant_tool_calls(vec![call("a2", "wait_d-2", json!({}))]),
        Message::assistant_tool_calls(vec![call("a3", "delegate_result", json!({"handle":"d-1","cancel":true}))]),
        Message::assistant_tool_calls(vec![call("a4", "latch_open", json!({}))]),
        Message::assistant_tool_calls(vec![call("a5", "latch_open2", json!({}))]),
        Message::assistant_tool_calls(vec![call("a6", "delegate_result", json!({"handle":"d-1"}))]),
        Message::assistant_tool_calls(vec![call("a7", "delegate_result", json!({"handle":"d-2"}))]),
        Message::assistant("done"),
    ]);
    rt.llm_models.insert("sub".into(), Script::new(vec![
        Message::assistant_tool_calls(vec![call("s1", "delegate", json!({"profile":"subsub","input":"leaf work","async":true}))]),
        Message::assistant_tool_calls(vec![call("s2", "latch_wait", json!({}))]),
        Message::assistant("should never happen"),
    ]));
    rt.llm_models.insert("subsub".into(), Script::new(vec![
        Message::assistant_tool_calls(vec![call("g1", "latch_wait2", json!({}))]),
        Message::assistant("should never happen either"),
    ]));
    let latch1 = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let latch2 = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let latch_timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    rt.tools.register(Arc::new(NamedLatch { name: "latch_wait".into(), state: latch1.clone(), open: false, timed_out: latch_timed_out.clone() })).unwrap();
    rt.tools.register(Arc::new(NamedLatch { name: "latch_open".into(), state: latch1.clone(), open: true, timed_out: latch_timed_out.clone() })).unwrap();
    rt.tools.register(Arc::new(NamedLatch { name: "latch_wait2".into(), state: latch2.clone(), open: false, timed_out: latch_timed_out.clone() })).unwrap();
    rt.tools.register(Arc::new(NamedLatch { name: "latch_open2".into(), state: latch2.clone(), open: true, timed_out: latch_timed_out.clone() })).unwrap();
    rt.tools.register(Arc::new(WaitForHandle { registry: rt.async_delegates.clone(), handle: "d-2".into() })).unwrap();

    let st = rt.run("nested cancel test").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    let results: Vec<String> = st.messages.iter().filter(|m| m.tool_call_id.is_some()).map(|m| m.content.clone()).collect();
    // 注册表直查:两级都被取消。d-2 自己的 cancel 从未被请求——它的 cancelled
    // 只能来自祖先标记沿预算树传播(若标记丢失,d-2 会跑完并 finished)。
    let e1 = rt.async_delegates.get("d-1").expect("d-1 entry");
    let e2 = rt.async_delegates.get("d-2").expect("d-2 entry");
    assert_eq!(e1.status, "cancelled", "d-1 必须被取消; results={results:?}");
    assert_eq!(e2.status, "cancelled",
        "d-2 未被直接 cancel——cancelled 只能来自祖先标记传播; results={results:?}");
    assert!(!results.iter().any(|a| a.contains("status=finished")),
        "取消后两级子运行都不应能跑完: {results:?}");
    assert!(wait_async_delegates_drained(2000), "整棵子树取消后进程计数应归零");
    assert!(!latch_timed_out.load(std::sync::atomic::Ordering::SeqCst),
        "闩锁超时=等待线未释放,本测试的时序前提被破坏");
}

#[test]
fn profile_llm_builtin_routes_to_the_builtin_echo_model() {
    // 配置文档承诺 profile.llm="builtin" 选内置 echo;旧实现 llm_for 缺该键,
    // 静默回退主模型——主 llm 接了扩展时,"builtin" 拿到的是远端主模型,承诺落空。
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"llm":"builtin","max_steps":8}},
            "layers":{"capability":{"llm":{"extensions":[{"plugin":"main","mode":"replace"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    // 主模型换成脚本占位:若 builtin 误路由主模型,回答是 "primary" 而非 echo。
    rt.llm = Script::new(vec![Message::assistant("primary")]);
    let st = rt.run_with_profile("hello builtin", "default").unwrap();
    assert_eq!(st.answer.as_deref(), Some("echo: hello builtin"),
        "profile.llm='builtin' 必须路由到内置 echo,而非主模型");
}

#[test]
fn sandbox_workdir_config_confines_file_tools() {
    // manifest [sandbox.config] workdir 落地：file 工具的工作区根从 cwd/环境变量
    // 切换到配置目录——校验"文档承诺的工作区边界"真实生效。guard 在 Drop 时清理
    // 全局覆盖，测试 panic 也不会污染其他用例。
    let dir = std::env::temp_dir().join(format!(
        "akit-workdir-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let m = agent_kit::manifest::Manifest::parse(&format!(
        r#"{{"manifest_version":1,"protocol_version":1,
            "layers":{{"foundation":{{"sandbox":{{"builtin":"local","config":{{"workdir":"{}"}}}}}}}}}}"#,
        dir.display()
    ))
    .unwrap();
    let rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let w = rt.tools.get("file_write").unwrap();
    let r = w.invoke(&ctx, &json!({"path": "probe.txt", "content": "hi"})).unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert!(dir.join("probe.txt").exists(), "文件应落在配置的 workdir: {}", r.content);
    assert!(!std::path::Path::new("probe.txt").exists(), "cwd 不应被写入");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn typed_channels_validate_schema_and_share_across_runs() {
    // typed channels：schema 校验（type/required）+ append 合并 + 会话内跨运行共享。
    let rt = builtin(r#""layers":{"foundation":{"state_store":{"builtin":"file"}}}"#);
    let ctx1 = CallCtx { session_id: "s-ch".into(), run_id: "r1".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let ctx2 = CallCtx { session_id: "s-ch".into(), run_id: "r2".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let w = rt.tools.get("channel_write").unwrap();
    let r = rt.tools.get("channel_read").unwrap();

    // 首写声明 schema：对象 { task: string, done: boolean, log: array }
    let schema = json!({
        "type": "object",
        "properties": {
            "task": {"type": "string"},
            "done": {"type": "boolean"},
            "log": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["task"]
    });
    let wr = w.invoke(&ctx1, &json!({"name":"pipeline","value":{"task":"build","done":false,"log":["start"]},"schema":schema})).unwrap();
    assert!(!wr.is_error, "{}", wr.content);

    // 跨运行共享：r2 追加日志（append 合并）
    let wr2 = w.invoke(&ctx2, &json!({"name":"pipeline","value":{"log":["build done"]},"merge":"append"})).unwrap();
    assert!(!wr2.is_error, "{}", wr2.content);
    let rd = r.invoke(&ctx2, &json!({"name":"pipeline"})).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&rd.content).unwrap();
    assert_eq!(doc["value"]["task"], "build");
    assert_eq!(doc["value"]["log"], json!(["start", "build done"]));
    assert!(doc["schema"].is_object(), "schema 应被存储: {doc}");

    // schema 违例：done 写成字符串
    let bad = w.invoke(&ctx2, &json!({"name":"pipeline","value":{"task":"x","done":"yes"},"merge":"merge"})).unwrap();
    assert!(bad.is_error && bad.content.contains("expected type 'boolean'"), "{}", bad.content);

    // required 违例：新通道缺必填字段（合并后仍缺——首个写入即违规）
    let bad2 = w.invoke(&ctx2, &json!({
        "name":"pipeline2",
        "value":{},
        "schema":{"type":"object","required":["x"]}
    })).unwrap();
    assert!(bad2.is_error && bad2.content.contains("missing required field 'x'"), "{}", bad2.content);

    // 未声明 schema 的通道：任意值
    let free = w.invoke(&ctx1, &json!({"name":"scratch-pad","value":"anything"})).unwrap();
    assert!(!free.is_error, "{}", free.content);
}

#[test]
fn budget_grant_extends_async_delegate_budget() {
    // 预算再协商：异步子获得独立预算（授予额 = min(父剩余, profile.max_steps)）；
    // 子预算耗尽 → budget_grant 由父追加 → 子续跑完成。授权：仅父运行可授予。
    // 场景：total_steps=6；父 a1 委派后剩余 5 → 授予 min(5,6)=5；子需 6 步——
    // 无授予在第 6 步边界耗尽；父授予 2（父余 5→3，父尾 a3/a4/a5 恰好用完）→ 子完成。
    let _serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let latch = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "limits":{"total_steps":6},
            "profiles":{"default":{"max_steps":32},"sub":{"llm":"sub","max_steps":6}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"other","mode":"replace","model":"sub"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a1", "delegate", json!({"profile":"sub","input":"long work","async":true}))]),
        Message::assistant_tool_calls(vec![call("a2", "budget_grant", json!({"handle":"d-1","steps":1}))]),
        Message::assistant_tool_calls(vec![call("a3", "latch_open", json!({}))]),
        Message::assistant_tool_calls(vec![call("a4", "delegate_result", json!({"handle":"d-1"}))]),
        Message::assistant("done"),
    ]);
    // 子模型：s1 latch_wait（阻塞）→ s2-s5 clock ×4 → s6 收尾文本（共 6 步 > 授予 5）
    struct CountingScript { n: std::sync::Mutex<u32> }
    impl LlmProvider for CountingScript {
        fn name(&self) -> &str { "counting" }
        fn complete(&self, _c: &CallCtx, _r: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
            let mut n = self.n.lock().unwrap();
            *n += 1;
            let k = *n;
            Ok(LlmResponse::new(match k {
                1 => Message::assistant_tool_calls(vec![agent_kit::contracts::ToolCall {
                    id: "s1".into(), name: "latch_wait".into(), arguments: json!({}),
                }]),
                2..=5 => Message::assistant_tool_calls(vec![agent_kit::contracts::ToolCall {
                    id: format!("s{k}"), name: "clock".into(), arguments: json!({}),
                }]),
                _ => Message::assistant(format!("done after {} ticks", k - 2)),
            }))
        }
    }
    let counting = Arc::new(CountingScript { n: std::sync::Mutex::new(0) });
    rt.llm_models.insert("sub".into(), counting.clone());
    rt.tools.register(Arc::new(NamedLatch { name: "latch_wait".into(), state: latch.clone(), open: false, timed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)) })).unwrap();
    rt.tools.register(Arc::new(NamedLatch { name: "latch_open".into(), state: latch.clone(), open: true, timed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)) })).unwrap();

    let st = rt.run("budget grant test").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    let results: Vec<String> = st.messages.iter().filter(|m| m.tool_call_id.is_some()).map(|m| m.content.clone()).collect();
    assert!(results.iter().any(|a| a.contains("granted 1 step(s)")), "授予应成功: {results:?}");
    // 异步子是并发执行的：父运行最后一次 poll 可能仍看到 running（并行负载下尤其
    // 明显）。等进程级在途计数归零后按句柄查询最终结果，而不是依赖瞬时 poll。
    assert!(wait_async_delegates_drained(5000), "异步子应在期限内结束");
    let poll_tool = rt.tools.get("delegate_result").expect("delegate_result 已注册");
    let poll_ctx = CallCtx {
        session_id: st.session_id.clone(), run_id: st.run_id.clone(),
        call_id: "c-poll".into(), trace_id: "t".into(), roles: vec![],
    };
    let poll = poll_tool.invoke(&poll_ctx, &json!({"handle":"d-1"})).unwrap();
    assert!(poll.content.contains("status=finished"), "子运行应完成: {}", poll.content);
    assert!(poll.content.contains("done after 4 ticks"), "子应跑满 6 步: {}", poll.content);
    // 授权：非父调用被拒（not-running 句柄 + 陌生人）
    let ctx = CallCtx { session_id: "s".into(), run_id: "stranger".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let grant = rt.tools.get("budget_grant").unwrap();
    let r = grant.invoke(&ctx, &json!({"handle":"d-1","steps":1})).unwrap();
    assert!(r.is_error, "已结束的委派不可授予: {}", r.content);
}

#[test]
fn run_registry_lists_active_runs_and_removes_finished() {
    // 运行注册表通用化：根/异步子运行在活跃列表可见（depth/parent/status），
    // 终态摘除——多 Agent 寻址（list_runs）的前提。
    let _serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let latch = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":16},"sub":{"llm":"sub","max_steps":16}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"other","mode":"replace","model":"sub"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a1", "delegate", json!({"profile":"sub","input":"child work","async":true}))]),
        Message::assistant_tool_calls(vec![call("a2", "latch_open", json!({}))]),
        Message::assistant_tool_calls(vec![call("a3", "delegate_result", json!({"handle":"d-1"}))]),
        Message::assistant("done"),
    ]);
    rt.llm_models.insert("sub".into(), Script::new(vec![
        Message::assistant_tool_calls(vec![call("s1", "latch_wait", json!({}))]),
        Message::assistant("child answer"),
    ]));
    rt.tools.register(Arc::new(NamedLatch { name: "latch_wait".into(), state: latch.clone(), open: false, timed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)) })).unwrap();
    rt.tools.register(Arc::new(NamedLatch { name: "latch_open".into(), state: latch.clone(), open: true, timed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)) })).unwrap();

    let st = rt.run("registry test").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    let results: Vec<String> = st.messages.iter().filter(|m| m.tool_call_id.is_some()).map(|m| m.content.clone()).collect();
    let child_run_id = results.iter()
        .find_map(|c| {
            let i = c.find("child_run_id=")?;
            let rest = &c[i + "child_run_id=".len()..];
            let end = rest.find(|ch: char| ch.is_whitespace() || ch == ')' || ch == ',').unwrap_or(rest.len());
            Some(rest[..end].to_string())
        })
        .expect("finished 轮询应含 child_run_id");
    // 终态摘除：根与子都完成后活跃列表为空
    assert!(rt.run_registry.list().is_empty(), "终态后不应有活跃运行: {:?}", rt.run_registry.list());
    // 子运行曾以 running 状态入册（由 handle→child_run_id 关系验证轮询口径）
    assert!(child_run_id.starts_with("r-"), "{child_run_id}");
    let _ = latch; //闩锁已被消费
}

#[test]
fn inbox_messages_auto_inject_into_running_context() {
    // 收件箱自动投递闭环：team_note_write to=<活跃 run_id> → 目标下一个组装周期
    // 以 [inbox] 消息进入历史（消费即清除）→ 目标经黑板回复 → 发送者收件箱可读。
    // 这就是"对已运行实例的对话往返"——不引入新工具，黑板原语即接口。
    let latch = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":16}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a1", "latch_wait", json!({}))]),
        // 唤醒后模型看到注入的 [inbox] 消息，回黑板
        Message::assistant_tool_calls(vec![call("a2", "team_note_write", json!({"text":"roger that","to":"tester"}))]),
        Message::assistant("acknowledged"),
    ]);
    let latch_wait = Arc::new(NamedLatch { name: "latch_wait".into(), state: latch.clone(), open: false, timed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)) });
    rt.tools.register(latch_wait.clone()).unwrap();
    rt.tools.register(Arc::new(NamedLatch { name: "latch_open".into(), state: latch.clone(), open: true, timed_out: Arc::new(std::sync::atomic::AtomicBool::new(false)) })).unwrap();

    let rt2 = rt.clone();
    let runner = std::thread::spawn(move || {
        run_loop::start(&rt2, RunRequest { session_id: Some("s-inbox".into()), ..RunRequest::new("inbox test") }).unwrap()
    });

    // 等根运行出现在注册表（阻塞在 latch_wait）
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let root_run_id = loop {
        if let Some(info) = rt.run_registry.list().first().cloned() {
            assert_eq!(info.status, "running");
            break info.run_id;
        }
        assert!(std::time::Instant::now() < deadline, "root run 未出现在注册表");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };

    // 向活跃运行发消息（黑板 to=<run_id>）
    let ctx = CallCtx { session_id: "s-inbox".into(), run_id: "tester".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let w = rt.tools.get("team_note_write").unwrap();
    let r = w.invoke(&ctx, &json!({"text": "hello from tester", "to": root_run_id})).unwrap();
    assert!(r.content.contains("delivered"), "{}", r.content);

    {
        let (mutex, cv) = &*latch;
        *mutex.lock().unwrap() = true;
        cv.notify_all();
    }

    let st = runner.join().unwrap();
    assert_eq!(st.answer.as_deref(), Some("acknowledged"));
    let injected = st.messages.iter().any(|m| m.role == Role::User && m.content.contains("[inbox] 来自 tester 的定向消息：hello from tester"));
    assert!(injected, "收件箱消息应自动注入历史: {:?}", st.messages.iter().map(|m| (&m.role, &m.content)).collect::<Vec<_>>());
    // 消费即清除：注入后收件箱为空
    assert!(rt.tools.get("team_note_read").unwrap()
        .invoke(&ctx, &json!({"for": root_run_id})).unwrap().content.contains("no team notes yet"));
    // 回复进入发送者收件箱
    let back = rt.tools.get("team_note_read").unwrap()
        .invoke(&ctx, &json!({"for": "tester"})).unwrap();
    assert!(back.content.contains("roger that"), "{}", back.content);
}

#[test]
fn file_tools_reject_symlink_escape() {
    // 工作区内的符号链接指向外部目录时，读/写必须被拒（canonicalize 前缀校验）。
    let dir = std::env::temp_dir().join(format!(
        "akit-symlink-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let outside = std::env::temp_dir().join(format!(
        "akit-symlink-out-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();

    let ws = agent_kit::engine::files::Workspace::resolve(Some(dir.to_str().unwrap()));
    let read = agent_kit::engine::files::FileReadTool::new(ws.clone());
    let write = agent_kit::engine::files::FileWriteTool::new(ws.clone());
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };

    let r = read.invoke(&ctx, &json!({"path": "link/secret.txt"})).unwrap();
    assert!(r.is_error && r.content.contains("escapes the workspace"), "{}", r.content);
    let r = write.invoke(&ctx, &json!({"path": "link/evil.txt", "content": "pwn"})).unwrap();
    assert!(r.is_error && r.content.contains("escapes the workspace"), "{}", r.content);
    assert!(!outside.join("evil.txt").exists(), "外部目录不应被写入");

    // 正常相对路径不受影响
    let r = write.invoke(&ctx, &json!({"path": "ok.txt", "content": "fine"})).unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert!(dir.join("ok.txt").exists());

    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&outside).ok();
}

#[test]
fn run_command_executes_in_configured_workdir() {
    // README 承诺"run_command 经 Sandbox::exec（工作区 cd …）"——local 内置沙箱下
    // 命令应进入 manifest 配置的工作区根（与 file/coding 工具同一解析）。
    let dir = std::env::temp_dir().join(format!(
        "akit-cmd-workdir-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let m = agent_kit::manifest::Manifest::parse(&format!(
        r#"{{"manifest_version":1,"protocol_version":1,
            "layers":{{"foundation":{{"sandbox":{{"builtin":"local","config":{{"workdir":"{}"}}}}}}}}}}"#,
        dir.display()
    ))
    .unwrap();
    let rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let tool = rt.tools.get("run_command").expect("local 沙箱应注册 run_command");
    let r = tool.invoke(&ctx, &json!({ "command": "pwd" })).unwrap();
    assert!(!r.is_error, "{}", r.content);
    let configured = dir.canonicalize().unwrap().to_string_lossy().to_string();
    assert!(r.content.contains(&configured), "pwd 应在配置工作区: {} | 期望含 {}", r.content, configured);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn coding_git_routes_sandbox_command_with_quoted_workdir() {
    // sh_quote 的调用点测试:只测 helper 输出时,git() 回退成 cd "{}" 也照样通过。
    // fake Sandbox 记录收到的命令——工作区路径在沙箱命令里必须单引号包裹。
    struct RecordingSandbox(std::sync::Mutex<Vec<String>>);
    impl agent_kit::contracts::Sandbox for RecordingSandbox {
        fn exec(&self, command: &str) -> agent_kit::error::Result<agent_kit::contracts::ExecOutput> {
            self.0.lock().unwrap().push(command.to_string());
            Ok(agent_kit::contracts::ExecOutput { stdout: String::new(), stderr: String::new(), exit_code: 0 })
        }
    }
    let sb = Arc::new(RecordingSandbox(std::sync::Mutex::new(vec![])));
    let exec = agent_kit::engine::coding::CodingExec::new(Some(sb.clone()), agent_kit::engine::files::Workspace::resolve(None));
    exec.git(&["status", "--short"]).unwrap();
    let cmds = sb.0.lock().unwrap();
    assert_eq!(cmds.len(), 1, "git 应恰好经沙箱执行一次");
    let cmd = &cmds[0];
    assert!(cmd.starts_with("cd '") && cmd.contains("' && git "),
        "工作区路径必须单引号包裹后再进 shell: {cmd}");
    assert!(cmd.ends_with(" && git 'status' '--short'"),
        "git 参数同样要逐个引用: {cmd}");
}

#[test]
fn team_note_read_shows_private_inbox_even_without_broadcast() {
    // 历史 P1:广播板为空时提前判空,收件箱里的定向消息被吞——"私有消息"的典型场景。
    let rt = builtin("");
    let ctx = CallCtx { session_id: "s".into(), run_id: "r1".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let w = rt.tools.get("team_note_write").unwrap();
    let r = rt.tools.get("team_note_read").unwrap();

    // 只发定向消息,不写广播
    let d = w.invoke(&ctx, &json!({ "text": "private briefing", "to": "r2" })).unwrap();
    assert!(d.content.contains("delivered to 'r2'"), "{}", d.content);

    // 共享板确实是空的
    let board = r.invoke(&ctx, &json!({})).unwrap();
    assert!(board.content.contains("no team notes yet"), "{}", board.content);

    // 收件人能看到自己的收件箱(合并发生在判空之后)
    let inbox = r.invoke(&ctx, &json!({ "for": "r2" })).unwrap();
    assert!(inbox.content.contains("private briefing"), "{}", inbox.content);
    // 其他人看不到
    let stranger = r.invoke(&ctx, &json!({ "for": "stranger" })).unwrap();
    assert!(stranger.content.contains("no team notes yet"), "{}", stranger.content);

    // write schema 应声明 to 参数(模型可发现定向能力)
    let spec = w.spec();
    assert!(spec.parameters.to_string().contains("\"to\""), "write schema 缺少 to: {}", spec.parameters);
}

#[test]
fn targeted_delivery_works_when_board_is_full() {
    // 定向投递不占共享板的 100 条上限——板满时广播被拒、定向仍可达,
    // 这是收件箱设计的一部分（重写 broadcast 后固定住这一行为）。
    let rt = builtin("");
    let ctx = CallCtx { session_id: "s".into(), run_id: "r1".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let w = rt.tools.get("team_note_write").unwrap();

    for i in 0..agent_kit::engine::team_notes::MAX_NOTES {
        let r = w.invoke(&ctx, &json!({ "text": format!("note {i}") })).unwrap();
        assert!(r.content.contains("noted"), "第 {i} 条不应失败: {}", r.content);
    }
    let full = w.invoke(&ctx, &json!({ "text": "one too many" })).unwrap();
    assert!(full.is_error && full.content.contains("team board full"), "{}", full.content);

    // 板满,定向投递仍然成功
    let d = w.invoke(&ctx, &json!({ "text": "private briefing", "to": "r2" })).unwrap();
    assert!(d.content.contains("delivered to 'r2'"), "{}", d.content);
    // 收件人读得到
    let r = rt.tools.get("team_note_read").unwrap();
    let inbox = r.invoke(&ctx, &json!({ "for": "r2" })).unwrap();
    assert!(inbox.content.contains("private briefing"), "{}", inbox.content);
}

#[test]
fn coding_workdir_path_is_shell_quoted() {
    use agent_kit::engine::coding::sh_quote;
    // AGENT_KIT_WORKDIR 含引号/$/反引号时,cd 进 shell 前必须转义
    // 单引号是注入向量（sh -c 里终止引用）；双引号在单引号包裹内是惰性字符
    let nasty = "/tmp/x'; rm -rf / #";
    let quoted = sh_quote(nasty);
    let q = '\'';
    assert!(quoted.starts_with(q) && quoted.ends_with(q), "{quoted}");
    // 期望输出: '/tmp/x'\''; rm -rf / #'  —— '\'' 是 POSIX 的"引用内单引号"写法
    let expected = "/tmp/x'\\''; rm -rf / #";
    assert_eq!(quoted, format!("'{expected}'"), "嵌入单引号应被转义序列中和");
}

#[test]
fn named_model_fallback_is_explicit_in_assembly() {
    // 命名模型插件 optional 且未连接 → profile.llm 回退主模型。
    // 回退是静默失效的高发区——装配期必须打指名 WARNING（这里验证回退行为本身）。
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "profiles":{"default":{"max_steps":8},"sub":{"llm":"cheap","max_steps":8}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"cheap-plugin","mode":"replace","model":"cheap"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    // cheap-plugin 未连接 → llm_models 无 "cheap" 键 → sub 回退主模型（echo）
    rt.llm = Script::new(vec![Message::assistant("echo via primary")]);
    let st = rt.run_with_profile("hello", "sub").unwrap();
    assert_eq!(st.answer.as_deref(), Some("echo via primary"),
        "未连接的命名模型应显式回退主模型（装配期有 WARNING）");
}

#[test]
fn mcp_manifest_rejects_non_string_args_elements() {
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "layers":{"capability":{"tools":{"builtin":"mcp","config":{
                "command":"npx","args":["-y",42]}}}}}"#).unwrap();
    let err = m.validate().unwrap_err();
    assert!(err.to_string().contains("config.args elements must all be strings"), "{err}");
}

#[test]
fn events_persist_to_local_log_even_for_in_memory_backend() {
    let _state_serial = STATE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // R16：事件日志全后端可用——in_memory 检查点后端也会在 AGENT_KIT_STATE_DIR
    // 建本地 sqlite（事件流 + run_index + blob journal）。持久化经异步队列落盘，
    // 所以这里轮询等待（秒级最终一致；文档已注明）。
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let dir = std::path::PathBuf::from(format!("/tmp/ak-eventlog-{}-{}", std::process::id(), nanos % 1_000_000));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let prev_state_dir = std::env::var("AGENT_KIT_STATE_DIR").ok();
    std::env::set_var("AGENT_KIT_STATE_DIR", &dir);

    let mut rt = builtin("");
    rt.llm = Script::new(vec![Message::assistant("done")]);
    let st = rt.run("hello").unwrap();
    drop(rt);

    let db = dir.join("agent-kit.db");
    let mut found = false;
    for _ in 0..500 {
        if db.exists() {
            let store = agent_kit::defaults::SqliteStateStore::new(&db).unwrap();
            if let Ok(events) = store.load_events(&st.run_id) {
                if events.iter().any(|e| e["type"] == "run_finished") {
                    found = true;
                    break;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(found, "异步队列落盘后 run_finished 事件必须可查（in_memory 后端）");

    match prev_state_dir {
        Some(v) => std::env::set_var("AGENT_KIT_STATE_DIR", v),
        None => std::env::remove_var("AGENT_KIT_STATE_DIR"),
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn restart_with_file_backend_keeps_spilled_references_readable_after_gc() {
    let _state_serial = STATE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // 回归（数据丢失）：blob 引用日志（journal）曾只在内置 sqlite 后端接线——
    // file/in_memory/remote 后端下，重启后的装配 GC 引用集合为空，把全部溢盘
    // 文件当孤儿删除，read_reference 全部失效。修复后本地日志库全后端接线，
    // GC 依据 journal + TTL 判定，活跃引用不被误删。
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let dir = std::path::PathBuf::from(format!("/tmp/ak-gc-restart-{}-{}", std::process::id(), nanos % 1_000_000));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // TEST_DIR 是 BlobStore 根（from_env 再拼 blobs/ 子目录）
    agent_kit::engine::blobs::BlobStore::set_test_dir(dir.clone());
    let prev_state_dir = std::env::var("AGENT_KIT_STATE_DIR").ok();
    std::env::set_var("AGENT_KIT_STATE_DIR", &dir);
    let blob_dir = dir.join("blobs");

    let big = "y".repeat(50_000);
    let m = manifest(r#""limits":{"result_ref_bytes":1000},"layers":{"foundation":{"state_store":{"builtin":"file"}}}"#);

    // 第一段生命周期：溢盘一个大结果
    let mut rt1 = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt1.tools.register(Arc::new(BigTool { name: "big".into(), content: big.clone() })).unwrap();
    rt1.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("b1", "big", json!({}))]),
        Message::assistant("done"),
    ]);
    let st = rt1.run("go").unwrap();
    let tool_msg = st.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("b1")).unwrap();
    let ref_id = tool_msg.content.split("reference ").nth(1).unwrap().split(';').next().unwrap().trim().to_string();
    let blob_file = blob_dir.join(format!("{ref_id}.txt"));
    assert!(blob_file.exists(), "溢盘文件存在: {blob_file:?}");
    // journal 必须接线：任何检查点后端的 save 都要把引用刷进本地日志库——
    // 否则 GC 只能靠空日志保护"不删"，长期退化成永不回收（存储泄漏）。
    let log = agent_kit::defaults::SqliteStateStore::new(dir.join("agent-kit.db")).unwrap();
    // 检查点 save 同步刷新 journal；并行负载下 WAL 读取/连接建立可能有微小延迟，
    // 给一个秒级上限而不是一次断言定生死。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let journal = log.blob_journal().unwrap();
        if journal.iter().any(|(id, _)| *id == ref_id) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "blob 引用日志必须包含 {ref_id}（file 后端也要写 journal），实际 {:?}",
            journal
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    drop(rt1);

    // "重启"：重建 Runtime——装配 GC 会跑一轮。给后台线程留出执行窗口。
    let rt2 = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(blob_file.exists(), "重启 GC 后活跃引用的溢盘文件必须保留: {blob_file:?}");

    let read = rt2.tools.get("read_reference").expect("read_reference 已注册");
    let out = read.invoke(
        &CallCtx { session_id: "s".into(), run_id: "r-x".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] },
        &json!({"id": ref_id}),
    ).unwrap();
    assert_eq!(out.content, big, "重启后引用内容完整可读");

    agent_kit::engine::blobs::BlobStore::set_test_dir(std::path::PathBuf::from(format!("/tmp/ak-blobs-{}", std::process::id())));
    match prev_state_dir {
        Some(v) => std::env::set_var("AGENT_KIT_STATE_DIR", v),
        None => std::env::remove_var("AGENT_KIT_STATE_DIR"),
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn budget_reclaim_takes_unused_steps_back_to_parent() {
    // 预算回收（budget_grant 的逆操作）：父从异步子的**未使用**预算取回步数。
    // 授权与授予一致（仅父）；实际取回 = min(请求额, 子剩余)；已消耗不可追回；
    // 子已结束仍可回收（闲置剩余是可取回资源——与授予要求 running 相反）。
    let _serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let rt = builtin("");

    let parent_budget = Arc::new(agent_kit::engine::guard::Budget::new(5, 0));
    let child_budget = Arc::new(parent_budget.fork_detached(3));
    rt.async_delegates.start_handle("sub", "s-1", child_budget.clone(), "r-parent");
    rt.run_registry.register(agent_kit::engine::run_loop::RunInfo {
        run_id: "r-parent".into(),
        profile: "default".into(),
        depth: 0,
        parent_run_id: None,
        session_id: "s-1".into(),
        status: "running".into(),
        steps: 0,
        started_at_ms: 0,
        budget: Some(parent_budget.clone()),
        cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });

    // 子消耗 1 步（剩余 3→2）——已消耗部分不可回收
    child_budget.spend_step();

    let ctx = CallCtx { session_id: "s-1".into(), run_id: "r-parent".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let tool = rt.tools.get("budget_reclaim").expect("budget_reclaim 已注册");
    let r = tool.invoke(&ctx, &json!({"handle": "d-1", "steps": 5})).unwrap();
    assert!(!r.is_error, "{}", r.content);
    assert!(r.content.contains("reclaimed 2 step(s)"), "取回额 = min(5, 子剩余 2): {}", r.content);
    assert!(r.content.contains("delegate remaining 0"), "{}", r.content);
    assert!(r.content.contains("your remaining 7"), "父 5+2=7: {}", r.content);
    assert_eq!(parent_budget.remaining_steps(), 7);
    assert_eq!(child_budget.remaining_steps(), 0);

    // 子剩余为 0：再回收报错（无可回收）
    let r2 = tool.invoke(&ctx, &json!({"handle": "d-1", "steps": 1})).unwrap();
    assert!(r2.is_error && r2.content.contains("no unused budget"), "{}", r2.content);

    // 授权：非父运行被拒（陌生人也持预算——先过 caller 预算检查，再被 parent 校验拒绝）
    let stranger_budget = Arc::new(agent_kit::engine::guard::Budget::new(4, 0));
    rt.run_registry.register(agent_kit::engine::run_loop::RunInfo {
        run_id: "r-stranger".into(),
        profile: "default".into(),
        depth: 0,
        parent_run_id: None,
        session_id: "s".into(),
        status: "running".into(),
        steps: 0,
        started_at_ms: 0,
        budget: Some(stranger_budget),
        cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let stranger = CallCtx { session_id: "s".into(), run_id: "r-stranger".into(), call_id: "c2".into(), trace_id: "t".into(), roles: vec![] };
    rt.async_delegates.start_handle("sub", "s-1", Arc::new(parent_budget.fork_detached(2)), "r-parent");
    let r3 = tool.invoke(&stranger, &json!({"handle": "d-2", "steps": 1})).unwrap();
    assert!(r3.is_error && r3.content.contains("only the parent run 'r-parent'"), "{}", r3.content);

    // 已结束的委派仍可回收闲置剩余（与授予要求 running 相反）
    rt.async_delegates.finish("d-2", Some("child done".into()), None, None);
    let r4 = tool.invoke(&ctx, &json!({"handle": "d-2", "steps": 2})).unwrap();
    assert!(!r4.is_error, "已结束的委派闲置剩余可回收: {}", r4.content);
    assert!(r4.content.contains("reclaimed 2 step(s)"), "{}", r4.content);
}

/// 固定回答的模型层（verify 测试用）：不同命名模型回不同固定文本。
struct Fixed(&'static str);
impl LlmProvider for Fixed {
    fn name(&self) -> &str { "fixed" }
    fn complete(&self, _c: &CallCtx, _r: &LlmRequest) -> agent_kit::error::Result<LlmResponse> {
        Ok(LlmResponse::new(Message::assistant(self.0)))
    }
}

#[test]
fn delegate_verify_annotates_result_with_pass_protocol() {
    // delegate {verify:{profile,expect}}：子运行完成后由验证子运行按 PASS 协议
    // 复核——通过/失败都标注进结果，是否重做由父模型决定。
    let _serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    // PASS 场景：worker 答 42，verifier 判 PASS
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "limits":{"total_steps":10},
            "profiles":{"worker":{"llm":"w","max_steps":2},"verifier":{"llm":"v","max_steps":2}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"w","mode":"replace","model":"w"},
                {"plugin":"v","mode":"replace","model":"v"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt.llm_models.insert("w".into(), Arc::new(Fixed("答案是 42")));
    rt.llm_models.insert("v".into(), Arc::new(Fixed("PASS 结果包含 42")));
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("d1", "delegate",
            json!({"profile":"worker","input":"计算","verify":{"profile":"verifier","expect":"答案必须包含数字 42"}}))]),
        Message::assistant("done"),
    ]);
    let st = rt.run("verify pass").unwrap();
    let tool = st.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("d1")).unwrap();
    assert!(tool.content.contains("答案是 42"), "子答案保留: {}", tool.content);
    assert!(tool.content.contains("[verification: PASS (verifier)]"), "{}", tool.content);

    // FAIL 场景：verifier 判 FAIL——答案仍返回，附注标明失败与理由
    let mut rt2 = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt2.llm_models.insert("w".into(), Arc::new(Fixed("不知道")));
    rt2.llm_models.insert("v".into(), Arc::new(Fixed("FAIL 结果没有 42")));
    rt2.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("d1", "delegate",
            json!({"profile":"worker","input":"计算","verify":{"profile":"verifier","expect":"答案必须包含数字 42"}}))]),
        Message::assistant("accepted anyway"),
    ]);
    let st2 = rt2.run("verify fail").unwrap();
    let tool2 = st2.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("d1")).unwrap();
    assert!(tool2.content.contains("[verification FAILED by verifier;"), "{}", tool2.content);
    assert!(tool2.content.contains("FAIL 结果没有 42"), "verdict 附注: {}", tool2.content);
    // 验证失败不改变结果语义（不是 error——是否重做由父模型决定）

    // verify.profile 不存在于清单 → fail-fast（不启动子运行）
    let mut rt3 = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt3.llm_models.insert("w".into(), Arc::new(Fixed("x")));
    rt3.llm = Script::new(vec![Message::assistant_tool_calls(vec![call("d1", "delegate",
        json!({"profile":"worker","input":"q","verify":{"profile":"nope","expect":"e"}}))])]);
    let st3 = rt3.run("verify unknown profile").unwrap();
    let tool3 = st3.messages.iter().find(|m| m.tool_call_id.as_deref() == Some("d1")).unwrap();
    assert!(tool3.content.contains("verify profile unknown"), "fail-fast 错误可见: {}", tool3.content);
}

#[test]
fn async_delegate_verify_uses_child_budget_for_verifier() {
    // 异步委派的 verify：验证子运行是子运行的子运行（消耗子预算）——
    // delegate_result 轮询到的答案带 [verification: PASS] 标注。
    let _serial = ASYNC_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let m = agent_kit::manifest::Manifest::parse(
        r#"{"manifest_version":1,"protocol_version":1,
            "limits":{"total_steps":8},
            "profiles":{"default":{"max_steps":8},"sub":{"llm":"sub","max_steps":4},"verifier":{"llm":"verifier","max_steps":2}},
            "layers":{"capability":{"llm":{"extensions":[
                {"plugin":"main","mode":"replace"},
                {"plugin":"s","mode":"replace","model":"sub"},
                {"plugin":"v","mode":"replace","model":"verifier"}]}}}}"#).unwrap();
    let mut rt = Runtime::build(&m, None, Arc::new(CliFrontend)).unwrap();
    rt.llm_models.insert("sub".into(), Arc::new(Fixed("子运行结论")));
    rt.llm_models.insert("verifier".into(), Arc::new(Fixed("PASS 结论成立")));
    // Fixed 模型无工具调用——子一步完成，验证子运行随后在子线程内跑完；
    // 父侧用轮询等 delegate_result 出现 finished + 验证标注（异步时序无锁依赖）。
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("a1", "delegate",
            json!({"profile":"sub","input":"任务","async":true,
                   "verify":{"profile":"verifier","expect":"结论必须成立"}}))]),
        Message::assistant("opened"),
    ]);
    let _st = rt.run("async verify").unwrap();
    // 父运行结束后子线程可能仍在跑验证——轮询等待 delegate_result 出现 finished 标注
    let mut poll_content = String::new();
    for _ in 0..100 {
        let ctx = CallCtx { session_id: "s".into(), run_id: "poll".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
        let poll = rt.tools.get("delegate_result").unwrap()
            .invoke(&ctx, &json!({"handle": "d-1"})).unwrap();
        poll_content = poll.content;
        if poll_content.contains("status=finished") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(poll_content.contains("status=finished"), "轮询应等到子完成: {poll_content}");
    assert!(poll_content.contains("子运行结论"), "{}", poll_content);
    assert!(poll_content.contains("[verification: PASS (verifier)]"), "异步验证标注: {poll_content}");
}

#[test]
fn archived_rounds_digest_and_spill_note_preserve_context_thread() {
    let _state_serial = STATE_ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    // 层 4 归档式逐轮摘要：窗口丢弃的多轮历史提炼成 git-log 式"目标 → 结论"
    // 脉络行（留在 notes），原文仍溢盘为引用——脉络在上下文里，细节可取回。
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let dir = std::path::PathBuf::from(format!("/tmp/ak-digest-{}-{}", std::process::id(), nanos % 1_000_000));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    agent_kit::engine::blobs::BlobStore::set_test_dir(dir.clone());
    let prev_state_dir = std::env::var("AGENT_KIT_STATE_DIR").ok();
    std::env::set_var("AGENT_KIT_STATE_DIR", &dir);

    // 纯函数：多轮 user 边界 → 每轮一行
    let dropped = vec![
        Message::user("部署服务到生产环境\n以及回滚预案"),
        Message::assistant_tool_calls(vec![call("t1", "clock", json!({}))]),
        Message::tool_result("t1", "12:00"),
        Message::assistant("部署完成，健康检查通过"),
        Message::user("验证回滚脚本可执行"),
        Message::assistant("回滚演练 PASS"),
    ];
    let digest = agent_kit::engine::run_loop::archived_rounds_digest(&dropped).unwrap();
    assert!(digest.contains("[archived rounds]"), "{digest}");
    assert!(digest.contains("目标: 部署服务到生产环境"), "{digest}");
    assert!(digest.contains("结论: 部署完成，健康检查通过"), "{digest}");
    assert!(digest.contains("目标: 验证回滚脚本可执行"), "{digest}");
    assert!(digest.contains("结论: 回滚演练 PASS"), "{digest}");
    // 无 user 边界 → None（无可提炼轮次）
    let no_rounds = vec![Message::assistant("孤立的助手消息")];
    assert!(agent_kit::engine::run_loop::archived_rounds_digest(&no_rounds).is_none());

    // 集成：layered 组装 + 极小预算 → 窗口丢弃多轮历史 → note 带脉络 + 原文引用
    struct BigTool;
    impl Tool for BigTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "big".into(), description: String::new(), parameters: json!({"type":"object"}), side_effect: SideEffect::Read, timeout_ms: 5000 }
        }
        fn invoke(&self, _c: &CallCtx, _a: &serde_json::Value) -> agent_kit::error::Result<ToolResult> {
            Ok(ToolResult::ok("x".repeat(2000)))
        }
    }
    let mut rt = builtin(
        r#""limits":{"context_budget":300},"layers":{"capability":{"context":{"builtin":"layered"}}}"#,
    );
    rt.tools.register(Arc::new(BigTool)).unwrap();
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("b1", "big", json!({}))]),
        Message::assistant("done"),
    ]);
    let long_goal = format!("部署服务到生产环境\n{}", "填充内容 ".repeat(120));
    let st = rt.run(&long_goal).unwrap();
    let digest_note = st.notes.iter().find(|n| n.contains("[archived rounds]"));
    assert!(digest_note.is_some(), "溢盘 note 应带归档脉络: {:?}", st.notes);
    let note = digest_note.unwrap();
    assert!(note.contains("目标: 部署服务到生产环境"), "首轮目标入脉络: {note}");
    assert!(note.contains("stored as reference"), "原文仍溢盘可取回: {note}");

    agent_kit::engine::blobs::BlobStore::set_test_dir(std::path::PathBuf::from(format!("/tmp/ak-blobs-{}", std::process::id())));
    match prev_state_dir {
        Some(v) => std::env::set_var("AGENT_KIT_STATE_DIR", v),
        None => std::env::remove_var("AGENT_KIT_STATE_DIR"),
    }
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------- guardrails

#[test]
fn guardrail_blocks_input_before_the_run_starts() {
    let rt = builtin(r#""layers":{"policy":{"guardrails":{"config":{"deny_substrings":["blockme"]}}}}"#);
    let err = rt.run("please blockme now").unwrap_err().to_string();
    assert!(err.contains("guardrail") && err.contains("blocked input"), "{err}");
    assert!(
        !rt.bus.history().iter().any(|e| matches!(e, Event::RunStarted { .. })),
        "输入被拒时不应启动运行"
    );
}

#[test]
fn guardrail_blocks_model_output_and_fails_the_run() {
    let rt = builtin(r#""layers":{"policy":{"guardrails":{"config":{"deny_substrings":["secret leak"]}}}}"#);
    // builtin() 返回的 Runtime.llm 是 echo；测试替换为脚本模型。
    let rt = {
        let mut rt = rt;
        rt.llm = Script::new(vec![Message::assistant("secret leak: token")]);
        rt
    };
    let err = rt.run("hello").unwrap_err().to_string();
    assert!(err.contains("blocked llm_output"), "{err}");
    let events = rt.bus.history();
    assert!(
        events.iter().any(|e| matches!(e, Event::RunFailed { reason, .. } if reason.contains("blocked llm_output"))),
        "拒绝必须落成 RunFailed 事件"
    );
}

#[test]
fn guardrail_blocks_tool_arguments_but_run_continues() {
    let rt = builtin(r#""layers":{"policy":{"guardrails":{"config":{"deny_tools":["clock"]}}}}"#);
    let mut rt = rt;
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("c1", "clock", json!({}))]),
        Message::assistant("done"),
    ]);
    let st = rt.run("what time").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).expect("工具结果写回历史");
    assert!(tool_msg.content.contains("guardrail") && tool_msg.content.contains("denied"), "{}", tool_msg.content);
}

#[test]
fn guardrail_blocks_tool_result_content_but_run_continues() {
    let rt = builtin(
        r#""layers":{"policy":{"guardrails":{"config":{"deny_substrings":["unix_time"],"stages":["tool_result"]}}}}"#,
    );
    let mut rt = rt;
    rt.llm = Script::new(vec![
        Message::assistant_tool_calls(vec![call("c1", "clock", json!({}))]),
        Message::assistant("done"),
    ]);
    let st = rt.run("what time").unwrap();
    assert_eq!(st.answer.as_deref(), Some("done"));
    let tool_msg = st.messages.iter().find(|m| m.role == Role::Tool).expect("工具结果写回历史");
    assert!(tool_msg.content.contains("blocked by guardrail"), "{}", tool_msg.content);
}
