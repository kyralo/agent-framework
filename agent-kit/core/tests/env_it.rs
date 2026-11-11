//! 依赖进程级环境变量的测试:单独成二进制——cargo 跨测试二进制是串行进程,
//! env 设置不会泄漏给并行的其他测试(曾导致 HybridMemoryStore 连接争用与工具缺失)。

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use agent_kit::contracts::Event;
use agent_kit::defaults::CliFrontend;
use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use agent_kit::runtime::Runtime;
use serde_json::json;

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
}

// ---------------------------------------------------------------- LlmSummarizer 经装配
