//! 多智能体协作的共享黑板：会话级团队笔记。
//!
//! `team_note_write` / `team_note_read` 内置工具按 session 隔离存取，
//! 同一会话的所有运行（含 delegate 子运行）互相可见——协作的"共享记忆"机制。
//! 存储复用会话草稿区（`__team_notes` 命名空间），天然受其 64 KiB 上限约束，
//! 防止协作内存无限膨胀；笔记内容由模型决定（策略），存取与上限是机制。

use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::engine::state::StateManager;

const NAMESPACE: &str = "__team_notes";
/// 每会话团队笔记条数上限(防无限追加顶满 64KB scratch 才报错——错误信息不可读)。
pub const MAX_NOTES: usize = 100;

pub struct TeamNotes {
    store: std::sync::Arc<StateManager>,
}

impl TeamNotes {
    pub fn new(store: std::sync::Arc<StateManager>) -> Self {
        TeamNotes { store }
    }

    fn entries(&self, session: &str) -> Vec<Value> {
        self.store
            .scratch_get(session, NAMESPACE)
            .ok()
            .flatten()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }
}

fn note_spec(name: &str, description: &str, with_text: bool) -> ToolSpec {
    let mut props = json!({});
    if with_text {
        props = json!({ "text": { "type": "string" },
                        "expect_version": { "type": "integer", "description": "Optimistic lock: last version you saw. Conflict if board head != this." } });
    }
    ToolSpec {
        name: name.to_string(),
        description: description.to_string(),
        parameters: json!({
            "type": "object",
            "properties": props,
            "required": if with_text { json!(["text"]) } else { json!([]) }
        }),
        side_effect: SideEffect::Read, // 协作内存：会话内状态，不触及外部世界
        timeout_ms: 2000,
    }
}

pub struct TeamNoteWrite {
    notes: TeamNotes,
}

impl TeamNoteWrite {
    pub fn new(notes: TeamNotes) -> Self {
        TeamNoteWrite { notes }
    }
}

impl Tool for TeamNoteWrite {
    fn spec(&self) -> ToolSpec {
        note_spec(
            "team_note_write",
            "Append a note to the session's shared team board. Visible to every agent (including sub-agents) in this session.",
            true,
        )
    }

    fn invoke(&self, ctx: &CallCtx, args: &Value) -> crate::error::Result<ToolResult> {
        let Some(text) = args.get("text").and_then(Value::as_str) else {
            return Ok(ToolResult::error("missing required argument: text"));
        };
        if text.trim().is_empty() {
            return Ok(ToolResult::error("text must not be empty"));
        }
        let current = self.notes.entries(&ctx.session_id);
        if current.len() >= MAX_NOTES {
            return Ok(ToolResult::error(format!(
                "team board full ({MAX_NOTES} notes); use team_note_read to review and team_note_write with expect_version to restructure"
            )));
        }
        // 乐观锁（§10.5.1）：声明 expect_version 时做 CAS——板头不匹配即冲突，
        // 调用方须重读最新板再基于新版本重试(放弃覆盖而非盲目覆盖)。
        if let Some(ev) = args.get("expect_version").and_then(Value::as_u64) {
            let head = current.last().and_then(|e| e.get("version")).and_then(Value::as_u64).unwrap_or(0);
            if head != ev {
                return Ok(ToolResult::error(format!(
                    "version conflict: board head is {head}, you expected {ev}; re-read with team_note_read and retry"
                )));
            }
        }
        let mut entries = current;
        let version = entries.len() as u64 + 1;
        entries.push(json!({ "text": text, "version": version, "run_id": ctx.run_id }));
        match self.notes.store.scratch_put(&ctx.session_id, NAMESPACE, Value::Array(entries)) {
            Ok(()) => Ok(ToolResult::ok(format!("noted (head_version={version})"))),
            Err(e) => Ok(ToolResult::error(format!("team board full or unavailable: {e}"))),
        }
    }
}

pub struct TeamNoteRead {
    notes: TeamNotes,
}

impl TeamNoteRead {
    pub fn new(notes: TeamNotes) -> Self {
        TeamNoteRead { notes }
    }
}

impl Tool for TeamNoteRead {
    fn spec(&self) -> ToolSpec {
        note_spec("team_note_read", "Read all notes on the session's shared team board.", false)
    }

    fn invoke(&self, ctx: &CallCtx, _args: &Value) -> crate::error::Result<ToolResult> {
        let entries = self.notes.entries(&ctx.session_id);
        if entries.is_empty() {
            return Ok(ToolResult::ok("(no team notes yet; head_version=0)"));
        }
        let head = entries.last().and_then(|e| e.get("version")).and_then(Value::as_u64).unwrap_or(0);
        let text = entries
            .iter()
            .enumerate()
            .map(|(i, e)| format!("{}. {}", i + 1, e.get("text").and_then(Value::as_str).unwrap_or("")))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ToolResult::ok(format!("{text}\n[head_version={head}]")))
    }
}
