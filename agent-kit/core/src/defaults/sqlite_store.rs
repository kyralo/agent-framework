//! SQLite checkpointer（内置名 `sqlite`）：真正的数据库持久化。
//!
//! 检查点、草稿区、事件历史存 SQLite（单文件、事务安全、支持并发读）。
//! 目录来自 `AGENT_KIT_STATE_DIR`（缺省 `./.agent-kit-state`），文件 `<dir>/agent-kit.db`。
//! 基座重启后完整恢复；支持按 session 查运行列表（inspect 工具的基础）。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::contracts::{RunState, StateStore};
use crate::error::{AgentError, Result};

pub struct SqliteStateStore {
    conn: Mutex<Connection>,
}

impl SqliteStateStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| AgentError::Storage(format!("cannot create {}: {e}", parent.display())))?;
        }
        let conn = Connection::open(&path)
            .map_err(|e| AgentError::Storage(format!("cannot open {}: {e}", path.display())))?;

        conn.execute_batch(r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;

            CREATE TABLE IF NOT EXISTS runs (
                run_id       TEXT PRIMARY KEY,
                parent_run_id TEXT,
                session_id   TEXT NOT NULL,
                profile      TEXT NOT NULL,
                status       TEXT NOT NULL,
                steps        INTEGER NOT NULL,
                state_json   TEXT NOT NULL,      -- 完整 RunState 序列化
                updated_at   TEXT DEFAULT (datetime('now'))
            );
            CREATE INDEX IF NOT EXISTS idx_runs_session ON runs(session_id);
            CREATE INDEX IF NOT EXISTS idx_runs_parent ON runs(parent_run_id);

            CREATE TABLE IF NOT EXISTS scratch (
                session_id  TEXT NOT NULL,
                namespace   TEXT NOT NULL,
                value_json  TEXT NOT NULL,
                PRIMARY KEY (session_id, namespace)
            );

            CREATE TABLE IF NOT EXISTS events (
                seq         INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id      TEXT NOT NULL,
                event_json  TEXT NOT NULL,
                created_at  TEXT DEFAULT (datetime('now'))
            );
            CREATE INDEX IF NOT EXISTS idx_events_run ON events(run_id);
        "#)
        .map_err(|e| AgentError::Storage(format!("schema init failed: {e}")))?;

        Ok(SqliteStateStore { conn: Mutex::new(conn) })
    }

    /// 从 `AGENT_KIT_STATE_DIR` 读目录，数据库文件 `<dir>/agent-kit.db`。
    pub fn from_env() -> Result<Self> {
        let dir = std::env::var("AGENT_KIT_STATE_DIR").unwrap_or_else(|_| ".agent-kit-state".to_string());
        Self::new(PathBuf::from(dir).join("agent-kit.db"))
    }

    /// 列出某会话的所有运行（inspect 工具用）。
    pub fn list_runs(&self, session_id: &str) -> Result<Vec<(String, String, u32)>> {
        let conn = self.conn.lock().map_err(|_| poisoned())?;
        let mut stmt = conn
            .prepare("SELECT run_id, status, steps FROM runs WHERE session_id = ? ORDER BY updated_at")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = vec![];
        for row in rows {
            out.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// 写入事件（可选，用于事件持久化）。
    pub fn save_event(&self, run_id: &str, event: &Value) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| poisoned())?;
        let json = serde_json::to_string(event)?;
        conn.execute("INSERT INTO events (run_id, event_json) VALUES (?, ?)", params![run_id, json])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    /// 读取某运行的事件（回放用）。
    pub fn load_events(&self, run_id: &str) -> Result<Vec<Value>> {
        let conn = self.conn.lock().map_err(|_| poisoned())?;
        let mut stmt = conn
            .prepare("SELECT event_json FROM events WHERE run_id = ? ORDER BY seq")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![run_id], |row| row.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = vec![];
        for row in rows {
            let json = row.map_err(|e| AgentError::Storage(e.to_string()))?;
            out.push(serde_json::from_str(&json)?);
        }
        Ok(out)
    }
}

fn poisoned() -> AgentError {
    AgentError::Storage("sqlite store poisoned".to_string())
}

impl SqliteStateStore {
    /// 全部 run id(GC 扫引用用)。
    pub fn all_run_ids(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut stmt = conn.prepare("SELECT run_id FROM runs")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = vec![];
        for r in rows {
            out.push(r.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        Ok(out)
    }
}

impl StateStore for SqliteStateStore {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        // 注意:此处返回 self 会借用冲突——由 StateManager 侧直接 downcast Arc 更干净,
        // 此方法保留给默认实现链(见 state.rs 的 inner_sqlite 备选路径)。
        None
    }

    fn save_run(&self, state: &RunState) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| poisoned())?;
        let json = serde_json::to_string(state)?;
        let status = format!("{:?}", state.status).to_lowercase();
        conn.execute(
            "INSERT INTO runs (run_id, parent_run_id, session_id, profile, status, steps, state_json)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(run_id) DO UPDATE SET
               status = excluded.status,
               steps = excluded.steps,
               state_json = excluded.state_json,
               updated_at = datetime('now')",
            params![
                state.run_id,
                state.parent_run_id,
                state.session_id,
                state.profile,
                status,
                state.steps,
                json,
            ],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    fn load_run(&self, run_id: &str) -> Result<Option<RunState>> {
        let conn = self.conn.lock().map_err(|_| poisoned())?;
        let json: Option<String> = conn
            .query_row("SELECT state_json FROM runs WHERE run_id = ?", params![run_id], |row| row.get(0))
            .optional()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        match json {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    fn save_scratch(&self, session_id: &str, scratch: &BTreeMap<String, Value>) -> Result<()> {
        let mut conn = self.conn.lock().map_err(|_| poisoned())?;
        let tx = conn.transaction().map_err(|e| AgentError::Storage(e.to_string()))?;
        tx.execute("DELETE FROM scratch WHERE session_id = ?", params![session_id])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        for (ns, value) in scratch {
            let json = serde_json::to_string(value)?;
            tx.execute(
                "INSERT INTO scratch (session_id, namespace, value_json) VALUES (?, ?, ?)",
                params![session_id, ns, json],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        }
        tx.commit().map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    fn load_scratch(&self, session_id: &str) -> Result<BTreeMap<String, Value>> {
        let conn = self.conn.lock().map_err(|_| poisoned())?;
        let mut stmt = conn
            .prepare("SELECT namespace, value_json FROM scratch WHERE session_id = ?")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (ns, json) = row.map_err(|e| AgentError::Storage(e.to_string()))?;
            out.insert(ns, serde_json::from_str(&json)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{Cursor, RunStatus};

    fn state(run_id: &str, steps: u32) -> RunState {
        RunState {
            run_id: run_id.to_string(),
            parent_run_id: None,
            session_id: "s-1".to_string(),
            profile: "default".to_string(),
            depth: 0,
            input: "go".to_string(),
            messages: vec![crate::contracts::Message::user("hello")],
            notes: vec![],
            steps,
            cursor: Cursor::AwaitModel,
            status: RunStatus::Running,
            pending_calls: vec![],
            answer: None,
            suspended: None,
            approved_call: None,
            roles: vec![],
            todos: vec![],
            revisions: 0,
            failure: None,
        }
    }

    #[test]
    fn roundtrip_and_restart_recovery() {
        let dir = std::env::temp_dir().join(format!("sqlite-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("test.db");

        let store = SqliteStateStore::new(&db_path).unwrap();
        store.save_run(&state("r-1", 1)).unwrap();
        store.save_run(&state("r-1", 5)).unwrap(); // upsert
        store.save_run(&state("r-2", 3)).unwrap();

        let mut scratch = BTreeMap::new();
        scratch.insert("planner".to_string(), serde_json::json!({"step": 3}));
        store.save_scratch("s-1", &scratch).unwrap();

        // 模拟重启
        let store2 = SqliteStateStore::new(&db_path).unwrap();
        let loaded = store2.load_run("r-1").unwrap().unwrap();
        assert_eq!(loaded.steps, 5, "同一 run 取最新状态");
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(store2.load_run("r-2").unwrap().unwrap().steps, 3);
        assert!(store2.load_run("r-missing").unwrap().is_none());
        assert_eq!(
            store2.load_scratch("s-1").unwrap().get("planner").cloned(),
            Some(serde_json::json!({"step": 3}))
        );

        // 按会话查运行列表
        let runs = store2.list_runs("s-1").unwrap();
        assert_eq!(runs.len(), 2);

        // 事件写入与回放
        store2.save_event("r-1", &serde_json::json!({"type": "run_started"})).unwrap();
        store2.save_event("r-1", &serde_json::json!({"type": "run_finished"})).unwrap();
        let events = store2.load_events("r-1").unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "run_started");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
