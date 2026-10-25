//! 待办板：规划（Planning）的引擎机制。
//!
//! 计划的内容是策略（Planner 槽位分解、或模型经 `todo_write` 自我规划/重规划），
//! 存取、上下文注入、检查点与事件是机制：
//! - 每个运行一张待办板（按 run_id 隔离；delegate 子运行各有一张）；
//! - 内循环每次调用模型前，把当前计划注入 system 提示（模型始终看得见自己的计划）；
//! - 每次状态迁移存检查点时同步快照进 RunState，挂起/崩溃恢复后计划不丢；
//! - 变更发布 `todo_updated` 事件。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::contracts::{CallCtx, Event, SideEffect, TodoItem, TodoStatus, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

#[derive(Default)]
pub struct TodoBoard {
    items: Mutex<BTreeMap<String, Vec<TodoItem>>>,
}

fn poisoned() -> AgentError {
    AgentError::Storage("todo board poisoned".to_string())
}

impl TodoBoard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, run_id: &str) -> Vec<TodoItem> {
        self.items.lock().map(|m| m.get(run_id).cloned().unwrap_or_default()).unwrap_or_default()
    }

    pub fn set(&self, run_id: &str, items: Vec<TodoItem>) -> Result<()> {
        self.items.lock().map_err(|_| poisoned())?.insert(run_id.to_string(), items);
        Ok(())
    }

    /// 清理终态运行的待办板(run 结束后计划不再被引用——防长驻服务内存增长)。
    pub fn cleanup(&self, run_id: &str) {
        if let Ok(mut m) = self.items.lock() {
            m.remove(run_id);
        }
    }

    /// 组进 system 提示的计划段落；无待办返回 None。
    pub fn note(&self, run_id: &str) -> Option<String> {
        let items = self.get(run_id);
        if items.is_empty() {
            return None;
        }
        let mut text = String::from("## Current plan\n");
        for item in &items {
            let mark = match item.status {
                TodoStatus::Pending => " ",
                TodoStatus::InProgress => ">",
                TodoStatus::Done => "x",
            };
            text.push_str(&format!("- [{mark}] {}\n", item.text));
        }
        text.push_str("Use the todo_write tool to update this plan (re-plan) as the task progresses.");
        Some(text)
    }
}

fn counts(items: &[TodoItem]) -> (usize, usize, usize) {
    let mut p = 0;
    let mut i = 0;
    let mut d = 0;
    for t in items {
        match t.status {
            TodoStatus::Pending => p += 1,
            TodoStatus::InProgress => i += 1,
            TodoStatus::Done => d += 1,
        }
    }
    (p, i, d)
}

/// 内置的 `todo_write` 工具：整体替换当前运行的待办列表（自我规划/重规划）。
/// 只读副作用（运行内状态，不触及外部世界），随调用上下文的 run_id 定位待办板。
pub struct TodoWriteTool {
    board: Arc<TodoBoard>,
    bus: Arc<crate::engine::events::EventBus>,
}

impl TodoWriteTool {
    pub fn new(board: Arc<TodoBoard>, bus: Arc<crate::engine::events::EventBus>) -> Self {
        TodoWriteTool { board, bus }
    }
}

fn status_of(v: &Value) -> Option<TodoStatus> {
    match v.as_str()? {
        "pending" => Some(TodoStatus::Pending),
        "in_progress" => Some(TodoStatus::InProgress),
        "done" => Some(TodoStatus::Done),
        _ => None,
    }
}

impl Tool for TodoWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo_write".to_string(),
            description: "Replace the current plan (todo list). The plan is shown to you in the \
system prompt each step; keep it current as the task progresses."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "text": { "type": "string" },
                                "status": { "type": "string", "enum": ["pending", "in_progress", "done"] }
                            },
                            "required": ["text"]
                        }
                    }
                },
                "required": ["todos"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 1000,
        }
    }

    fn invoke(&self, ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let Some(list) = args.get("todos").and_then(Value::as_array) else {
            return Ok(ToolResult::error("missing required argument: todos"));
        };
        let mut items = Vec::with_capacity(list.len());
        for (i, v) in list.iter().enumerate() {
            let Some(text) = v.get("text").and_then(Value::as_str) else {
                return Ok(ToolResult::error(format!("todos[{i}].text (string) is required")));
            };
            let status = match v.get("status") {
                None => TodoStatus::Pending,
                Some(s) => status_of(s).ok_or_else(|| {
                    AgentError::Tool(format!("todos[{i}].status must be pending/in_progress/done"))
                })?,
            };
            items.push(TodoItem { text: text.to_string(), status });
        }
        self.board.set(&ctx.run_id, items)?;
        let (pending, in_progress, done) = counts(&self.board.get(&ctx.run_id));
        self.bus.publish(Event::TodoUpdated { run_id: ctx.run_id.clone(), pending, in_progress, done });
        Ok(ToolResult::ok(format!(
            "plan updated: {pending} pending, {in_progress} in progress, {done} done"
        )))
    }
}
