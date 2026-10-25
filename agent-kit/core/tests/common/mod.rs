#![allow(dead_code)]
//! 集成测试共用的小工具：脚本化的模型、计数工具、清单构造。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_kit::contracts::*;
use agent_kit::error::Result;
use agent_kit::manifest::Manifest;
use serde_json::{json, Value};

/// 按顺序吐出预先写好的消息，并记录每次收到的请求。
pub struct Script {
    queue: Mutex<VecDeque<Message>>,
    pub seen: Mutex<Vec<LlmRequest>>,
}

impl Script {
    pub fn new(msgs: Vec<Message>) -> Arc<Script> {
        Arc::new(Script { queue: Mutex::new(msgs.into()), seen: Mutex::new(vec![]) })
    }
}

impl LlmProvider for Script {
    fn name(&self) -> &str {
        "test:script"
    }

    fn complete(&self, _ctx: &CallCtx, req: &LlmRequest) -> Result<LlmResponse> {
        self.seen.lock().unwrap().push(req.clone());
        let message = self.queue.lock().unwrap().pop_front().unwrap_or_else(|| Message::assistant("script exhausted"));
        Ok(LlmResponse { message, total_tokens: 0 })
    }
}

pub fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall { id: id.to_string(), name: name.to_string(), arguments: args }
}

/// 调用次数可见的工具。
pub struct CountingTool {
    pub name: String,
    pub side_effect: SideEffect,
    pub count: Arc<AtomicUsize>,
}

impl CountingTool {
    pub fn new(name: &str, side_effect: SideEffect) -> (Arc<CountingTool>, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        (Arc::new(CountingTool { name: name.to_string(), side_effect, count: count.clone() }), count)
    }
}

impl Tool for CountingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: String::new(),
            parameters: json!({"type": "object"}),
            side_effect: self.side_effect,
            timeout_ms: 1000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, _args: &Value) -> Result<ToolResult> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult::ok(format!("{} ok", self.name)))
    }
}

pub fn n(c: &Arc<AtomicUsize>) -> usize {
    c.load(Ordering::SeqCst)
}

pub fn manifest(extra: &str) -> Manifest {
    let sep = if extra.trim().is_empty() { "" } else { "," };
    Manifest::parse(&format!(r#"{{"manifest_version":1,"protocol_version":1{sep}{extra}}}"#)).unwrap()
}
