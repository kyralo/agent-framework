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
/// 定向消息收件箱：`to` 指向运行/profile 的条目存入收件人的私有命名空间，
/// 不占共享板的 100 条上限（每收件箱同样受 64KiB/100 条 scratch 限制）。
const INBOX_PREFIX: &str = "__team_inbox:";
const INBOX_MAX: usize = 100;

fn inbox_namespace(recipient: &str) -> String {
    format!("{INBOX_PREFIX}{recipient}")
}
/// 每会话团队笔记条数上限(防无限追加顶满 64KB scratch 才报错——错误信息不可读)。
pub const MAX_NOTES: usize = 100;

pub struct TeamNotes {
    store: std::sync::Arc<StateManager>,
    /// 写入互斥:scratch 是"读-改-写"非原子,进程内经本实例的广播/投递全部串行化
    /// （写工具与读工具各持一个 TeamNotes 实例,但只有写路径做 RMW）。
    /// 注意:这只是**进程内**锁——多进程共享 remote state_store 时 RMW 竞态仍在,
    /// 广播板的 CAS 上限保护同理会弱化为尽力而为。
    write_lock: std::sync::Arc<std::sync::Mutex<()>>,
}

impl TeamNotes {
    pub fn new(store: std::sync::Arc<StateManager>) -> Self {
        TeamNotes { store, write_lock: std::sync::Arc::new(std::sync::Mutex::new(())) }
    }

    fn entries(&self, session: &str) -> Vec<Value> {
        self.store
            .scratch_get(session, NAMESPACE)
            .ok()
            .flatten()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    /// 定向投递：写入收件人的私有收件箱（不占共享板上限）。
    /// RMW 非原子:并发投递同一收件箱会互相覆盖——写入锁串行化全部投递。
    fn deliver(&self, session: &str, recipient: &str, entry: Value) -> crate::error::Result<()> {
        let _delivery = self.write_lock.lock().unwrap_or_else(|p| p.into_inner());
        let ns = inbox_namespace(recipient);
        let mut inbox = self
            .store
            .scratch_get(session, &ns)
            .ok()
            .flatten()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        if inbox.len() >= INBOX_MAX {
            return Err(crate::error::AgentError::Storage(format!(
                "inbox for '{recipient}' is full ({INBOX_MAX} messages)"
            )));
        }
        inbox.push(entry);
        self.store.scratch_put(session, &ns, Value::Array(inbox))
    }

    /// 读取收件人的私有收件箱（peek——读不清空，模型可重复查阅）。
    fn inbox(&self, session: &str, recipient: &str) -> Vec<Value> {
        self.store
            .scratch_get(session, &inbox_namespace(recipient))
            .ok()
            .flatten()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    /// 取走（消费）发给某运行收件箱的全部消息——run_loop 每次组装上下文时调用：
    /// 投递即送达、读取即清除。持写入锁，与 deliver/broadcast 互斥。
    pub fn take_inbox(&self, session: &str, recipient: &str) -> crate::error::Result<Vec<(String, String)>> {
        let _write = self.write_lock.lock().unwrap_or_else(|p| p.into_inner());
        let ns = inbox_namespace(recipient);
        let inbox = self
            .store
            .scratch_get(session, &ns)
            .ok()
            .flatten()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        if inbox.is_empty() {
            return Ok(vec![]);
        }
        self.store.scratch_put(session, &ns, Value::Array(vec![]))?;
        Ok(inbox
            .iter()
            .filter_map(|e| {
                let from = e.get("from").and_then(Value::as_str).unwrap_or("?").to_string();
                let text = e.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                if text.is_empty() { None } else { Some((from, text)) }
            })
            .collect())
    }

    /// 广播写入：满板检查 / CAS / 追加 / 回写**全程持写入锁**——
    /// 否则两个并发 write 的读-改-写互相覆盖（丢笔记）且版本号可能重复。
    fn broadcast(&self, session: &str, run_id: &str, text: &str, expect_version: Option<u64>) -> BroadcastOutcome {
        let _write = self.write_lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut entries = self.entries(session);
        if entries.len() >= MAX_NOTES {
            return BroadcastOutcome::Full;
        }
        // 乐观锁（§10.5.1）：声明 expect_version 时做 CAS——板头不匹配即冲突。
        if let Some(ev) = expect_version {
            let head = entries.last().and_then(|e| e.get("version")).and_then(Value::as_u64).unwrap_or(0);
            if head != ev {
                return BroadcastOutcome::Conflict { head, expected: ev };
            }
        }
        let version = entries.len() as u64 + 1;
        entries.push(json!({ "text": text, "version": version, "run_id": run_id, "to": "*" }));
        match self.store.scratch_put(session, NAMESPACE, Value::Array(entries)) {
            Ok(()) => BroadcastOutcome::Noted(version),
            Err(e) => BroadcastOutcome::Store(e),
        }
    }
}

/// 广播写入的结果（invoke 层映射为具体的错误文案）。
enum BroadcastOutcome {
    Noted(u64),
    Full,
    Conflict { head: u64, expected: u64 },
    Store(crate::error::AgentError),
}

fn note_spec(name: &str, description: &str, with_text: bool) -> ToolSpec {
    let mut props = json!({});
    if with_text {
        props = json!({ "text": { "type": "string" },
                        "to": { "type": "string", "description": "Optional recipient (run_id or profile name). Delivered to their private inbox instead of the shared board." },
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
    notes: std::sync::Arc<TeamNotes>,
}

impl TeamNoteWrite {
    pub fn new(notes: std::sync::Arc<TeamNotes>) -> Self {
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
        let to = args.get("to").and_then(Value::as_str).unwrap_or("*").to_string();
        if to != "*" {
            // 定向投递：进收件人私有收件箱（共享板只留广播,定向不再占板）
            let entry = json!({ "text": text, "from": ctx.run_id, "to": to });
            return match self.notes.deliver(&ctx.session_id, &to, entry) {
                Ok(()) => Ok(ToolResult::ok(format!(
                    "delivered to '{to}' (private inbox; recipient reads with team_note_read for=\"{to}\")"
                ))),
                Err(e) => Ok(ToolResult::error(format!("deliver failed: {e}"))),
            };
        }
        let expect_version = args.get("expect_version").and_then(Value::as_u64);
        match self.notes.broadcast(&ctx.session_id, &ctx.run_id, text, expect_version) {
            BroadcastOutcome::Noted(version) => Ok(ToolResult::ok(format!("noted (head_version={version})"))),
            BroadcastOutcome::Full => Ok(ToolResult::error(format!(
                "team board full ({MAX_NOTES} notes); use team_note_read to review and team_note_write with expect_version to restructure"
            ))),
            BroadcastOutcome::Conflict { head, expected } => Ok(ToolResult::error(format!(
                "version conflict: board head is {head}, you expected {expected}; re-read with team_note_read and retry"
            ))),
            BroadcastOutcome::Store(e) => Ok(ToolResult::error(format!("team board full or unavailable: {e}"))),
        }
    }
}

pub struct TeamNoteRead {
    notes: std::sync::Arc<TeamNotes>,
}

impl TeamNoteRead {
    pub fn new(notes: std::sync::Arc<TeamNotes>) -> Self {
        TeamNoteRead { notes }
    }
}

impl Tool for TeamNoteRead {
    fn spec(&self) -> ToolSpec {
        let mut spec = note_spec("team_note_read", "Read the session board (broadcast notes). Optional 'for' additionally includes your private inbox — messages delivered to that name via team_note_write to=<name>.", false);
        spec.parameters = json!({
            "type": "object",
            "properties": { "for": { "type": "string", "description": "Only broadcast notes plus notes addressed to this name (run_id or profile)" } }
        });
        spec
    }

    fn invoke(&self, ctx: &CallCtx, args: &Value) -> crate::error::Result<ToolResult> {
        let entries = self.notes.entries(&ctx.session_id);
        let head = entries.last().and_then(|e| e.get("version")).and_then(Value::as_u64).unwrap_or(0);
        // 定向消息:`for` = 广播板 + 自己的收件箱;不带 `for` = 只看广播板
        // （定向条目在收件人私有收件箱,不再出现在共享板上）。
        // 注意:必须合并收件箱之后再判空——只有定向消息、没有广播时,提前判空会吞掉私有收件箱。
        let mut combined: Vec<String> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| format!("{}. {}", i + 1, e.get("text").and_then(Value::as_str).unwrap_or("")))
            .collect();
        if let Some(me) = args.get("for").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            for e in self.notes.inbox(&ctx.session_id, me) {
                combined.push(format!("→ {}", e.get("text").and_then(Value::as_str).unwrap_or("")));
            }
        }
        if combined.is_empty() {
            return Ok(ToolResult::ok("(no team notes yet; head_version=0)"));
        }
        Ok(ToolResult::ok(format!(
            "{}\n[head_version={head}]",
            combined.join("\n")
        )))
    }
}
