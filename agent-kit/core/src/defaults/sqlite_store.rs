//! SQLite checkpointer（内置名 `sqlite`）：真正的数据库持久化。
//!
//! 检查点、草稿区、事件历史存 SQLite（单文件、事务安全、支持并发读）。
//! 目录来自 `AGENT_KIT_STATE_DIR`（缺省 `./.agent-kit-state`），文件 `<dir>/agent-kit.db`。
//! 基座重启后完整恢复；支持按 session 查运行列表（inspect 工具的基础）。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::contracts::{RunState, SessionSnapshot, StateStore};
use crate::error::{AgentError, Result};

pub struct SqliteStateStore {
    conn: Mutex<Connection>,
    /// journal 写失败计数与首次失败时刻（毫秒）：blob GC 据此进入保守模式——
    /// journal 可能缺新引用时宁可少删（存储增长），绝不误删活跃溢盘文件。
    journal_write_errors: AtomicU64,
    journal_first_error_ms: AtomicI64,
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
            PRAGMA busy_timeout = 5000;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -16000;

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

            CREATE TABLE IF NOT EXISTS sessions (
                session_id   TEXT PRIMARY KEY,
                snapshot_json TEXT NOT NULL,
                updated_at   TEXT DEFAULT (datetime('now'))
            );

            CREATE TABLE IF NOT EXISTS events (
                seq         INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id      TEXT NOT NULL,
                event_json  TEXT NOT NULL,
                created_at  TEXT DEFAULT (datetime('now'))
            );
            CREATE INDEX IF NOT EXISTS idx_events_run ON events(run_id);
            CREATE INDEX IF NOT EXISTS idx_events_created ON events(created_at);
        "#)
        .map_err(|e| AgentError::Storage(format!("schema init failed: {e}")))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS blob_refs (
                blob_id TEXT PRIMARY KEY,
                last_seen INTEGER NOT NULL
            )",
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS run_index (
                run_id      TEXT PRIMARY KEY,
                session_id  TEXT NOT NULL,
                profile     TEXT NOT NULL,
                status      TEXT NOT NULL,
                steps       INTEGER,
                updated_at  TEXT DEFAULT (datetime('now'))
            );
            CREATE INDEX IF NOT EXISTS idx_run_index_session ON run_index(session_id);
            CREATE INDEX IF NOT EXISTS idx_run_index_updated ON run_index(updated_at);",
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(SqliteStateStore {
            conn: Mutex::new(conn),
            journal_write_errors: AtomicU64::new(0),
            journal_first_error_ms: AtomicI64::new(0),
        })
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
            .prepare_cached("SELECT run_id, status, steps FROM runs WHERE session_id = ? ORDER BY updated_at")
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

    /// blob 引用日志：某 run 引用的溢盘 id 刷新 last_seen（blob GC 的存活依据）。
    /// 批量包入单个事务并使用 prepare_cached，避免逐条 WAL 提交放大写延迟。
    /// 写失败计入 journal 健康统计（GC 据此保守跳过删除），错误本身返回给调用方。
    pub fn blob_touch(&self, ids: &[String], now_ms: i64) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let result = on_locked(|| {
            let mut conn = self.conn.lock().map_err(|_| poisoned())?;
            let tx = conn.transaction().map_err(|e| AgentError::Storage(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare_cached(
                        "INSERT INTO blob_refs (blob_id, last_seen) VALUES (?, ?)
                         ON CONFLICT(blob_id) DO UPDATE SET last_seen = excluded.last_seen",
                    )
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                for id in ids {
                    stmt.execute(params![id, now_ms])
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                }
            }
            tx.commit().map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(())
        });
        if result.is_err() {
            self.journal_write_errors.fetch_add(1, Ordering::Relaxed);
            self.journal_first_error_ms.compare_exchange(0, now_ms, Ordering::Relaxed, Ordering::Relaxed).ok();
        }
        result
    }

    /// journal 健康：(写失败次数, 首次失败时刻毫秒；0 = 从未失败)。
    pub fn journal_health(&self) -> (u64, i64) {
        (self.journal_write_errors.load(Ordering::Relaxed), self.journal_first_error_ms.load(Ordering::Relaxed))
    }

    /// 修剪 last_seen 早于 cutoff 的 journal 行（其文件已由同轮 GC 删除）。
    /// 返回删除行数；journal 行只增不减会让长驻基座的日志库无限膨胀。
    pub fn prune_blob_refs(&self, cutoff_ms: i64) -> Result<usize> {
        on_locked(|| {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            conn.execute("DELETE FROM blob_refs WHERE last_seen < ?", params![cutoff_ms])
                .map_err(|e| AgentError::Storage(e.to_string()))
        })
    }

    /// 全部已登记的 blob 引用及其最近出现时间。
    pub fn blob_journal(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock().map_err(|_| poisoned())?;
        let mut stmt = conn
            .prepare("SELECT blob_id, last_seen FROM blob_refs")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(|e| AgentError::Storage(e.to_string()))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    pub fn save_event(&self, run_id: &str, event: &Value) -> Result<()> {
        // 序列化移出 SQLite 互斥锁，减少持锁时间。
        let json = serde_json::to_string(event)?;
        on_locked(|| {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            let mut stmt = conn
                .prepare_cached("INSERT INTO events (run_id, event_json) VALUES (?, ?)")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            stmt.execute(params![run_id, json])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(())
        })
    }

    /// 批量写入已序列化事件（单事务 + prepare_cached），用于异步事件落盘线程大幅降低 WAL 事务次数。
    pub fn save_events_batch(&self, batch: &[(String, String)]) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        on_locked(|| {
            let mut conn = self.conn.lock().map_err(|_| poisoned())?;
            let tx = conn.transaction().map_err(|e| AgentError::Storage(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare_cached("INSERT INTO events (run_id, event_json) VALUES (?, ?)")
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                for (run_id, json) in batch {
                    stmt.execute(params![run_id, json])
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                }
            }
            tx.commit().map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(())
        })
    }

    /// 读取某运行的事件（回放用）。
    pub fn load_events(&self, run_id: &str) -> Result<Vec<Value>> {
        let raw: Vec<String> = {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            let mut stmt = conn
                .prepare_cached("SELECT event_json FROM events WHERE run_id = ? ORDER BY seq")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![run_id], |row| row.get::<_, String>(0))
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let mut buf = vec![];
            for row in rows {
                buf.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
            buf
        };
        let mut out = Vec::with_capacity(raw.len());
        for json in raw {
            out.push(serde_json::from_str(&json)?);
        }
        Ok(out)
    }

    /// 删除某时间点之前的事件（保留期修剪）；返回删除行数。
    pub fn delete_events_before(&self, cutoff_ms: i64) -> Result<usize> {
        on_locked(|| {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            // created_at 是 ISO-8601 UTC `YYYY-MM-DD HH:MM:SS`，与 datetime(?, 'unixepoch')
            // 同格式且字典序单调，可直接命中 idx_events_created 索引（避免 CAST(strftime) 全表扫描）。
            let cutoff_secs = cutoff_ms / 1000;
            let mut stmt = conn
                .prepare_cached("DELETE FROM events WHERE created_at < datetime(?, 'unixepoch')")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let n = stmt
                .execute(params![cutoff_secs])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(n)
        })
    }

    /// run_index：运行元数据镜像（事件日志侧维护）——检查点不在本地 sqlite 时
    /// （in_memory/file/远端后端），`inspect --session` 仍可列出会话的运行。
    pub fn upsert_run_index(
        &self,
        run_id: &str,
        session_id: &str,
        profile: &str,
        status: &str,
        steps: Option<u32>,
    ) -> Result<()> {
        on_locked(|| {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO run_index (run_id, session_id, profile, status, steps)
                     VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT(run_id) DO UPDATE SET
                       session_id = excluded.session_id,
                       profile = excluded.profile,
                       status = excluded.status,
                       steps = COALESCE(excluded.steps, run_index.steps),
                       updated_at = datetime('now')",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            stmt.execute(params![run_id, session_id, profile, status, steps])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(())
        })
    }

    /// 修剪 updated_at 早于 cutoff 的 run_index 行（与事件保留期同轮执行）。
    pub fn delete_run_index_before(&self, cutoff_ms: i64) -> Result<usize> {
        on_locked(|| {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            let mut stmt = conn
                .prepare_cached("DELETE FROM run_index WHERE updated_at < datetime(?, 'unixepoch')")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            stmt.execute(params![cutoff_ms / 1000])
                .map_err(|e| AgentError::Storage(e.to_string()))
        })
    }

    /// 按会话列 run_index（steps 未知时为 None——事件流不携带步数）。
    pub fn list_indexed_runs(&self, session_id: &str) -> Result<Vec<(String, String, Option<u32>)>> {
        let conn = self.conn.lock().map_err(|_| poisoned())?;
        let mut stmt = conn
            .prepare_cached("SELECT run_id, status, steps FROM run_index WHERE session_id = ? ORDER BY updated_at")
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


/// 跨连接/跨进程的写锁争用重试:`busy_timeout` 对个别 WAL 锁升级场景不生效,
/// 这里对 "database is locked/table is locked" 做显式退避重试(生产场景:serve 期间
/// 另起 inspect/attribute 读同一库也是常态)。
fn on_locked<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut wait = Duration::from_millis(20);
    for attempt in 0..10 {
        match f() {
            Err(AgentError::Storage(m)) if m.contains("locked") && attempt < 9 => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(Duration::from_millis(500));
            }
            other => return other,
        }
    }
    unreachable!("retry loop always returns within 10 attempts")
}

impl StateStore for SqliteStateStore {
    fn supports_sessions(&self) -> bool { true }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        // 注意:此处返回 self 会借用冲突——由 StateManager 侧直接 downcast Arc 更干净,
        // 此方法保留给默认实现链(见 state.rs 的 inner_sqlite 备选路径)。
        None
    }

    fn save_run(&self, state: &RunState) -> Result<()> {
        // 大状态序列化移到锁外，避免阻塞同库其他读写线程。
        let json = serde_json::to_string(state)?;
        let status = format!("{:?}", state.status).to_lowercase();
        on_locked(|| {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO runs (run_id, parent_run_id, session_id, profile, status, steps, state_json)
                     VALUES (?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT(run_id) DO UPDATE SET
                       status = excluded.status,
                       steps = excluded.steps,
                       state_json = excluded.state_json,
                       updated_at = datetime('now')",
                )
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            stmt.execute(params![
                state.run_id,
                state.parent_run_id,
                state.session_id,
                state.profile,
                status,
                state.steps,
                json,
            ])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(())
        })
    }

    fn load_run(&self, run_id: &str) -> Result<Option<RunState>> {
        let json: Option<String> = {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            let mut stmt = conn
                .prepare_cached("SELECT state_json FROM runs WHERE run_id = ?")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            stmt.query_row(params![run_id], |row| row.get(0))
                .optional()
                .map_err(|e| AgentError::Storage(e.to_string()))?
        };
        match json {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    fn save_scratch(&self, session_id: &str, scratch: &BTreeMap<String, Value>) -> Result<()> {
        let mut encoded = Vec::with_capacity(scratch.len());
        for (ns, value) in scratch {
            encoded.push((ns.as_str(), serde_json::to_string(value)?));
        }
        on_locked(|| {
            let mut conn = self.conn.lock().map_err(|_| poisoned())?;
            let tx = conn.transaction().map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.execute("DELETE FROM scratch WHERE session_id = ?", params![session_id])
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            {
                let mut stmt = tx
                    .prepare_cached("INSERT INTO scratch (session_id, namespace, value_json) VALUES (?, ?, ?)")
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                for (ns, json) in &encoded {
                    stmt.execute(params![session_id, ns, json])
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                }
            }
            tx.commit().map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(())
        })
    }

    fn load_scratch(&self, session_id: &str) -> Result<BTreeMap<String, Value>> {
        let raw: Vec<(String, String)> = {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            let mut stmt = conn
                .prepare_cached("SELECT namespace, value_json FROM scratch WHERE session_id = ?")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![session_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let mut buf = Vec::new();
            for row in rows {
                buf.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
            }
            buf
        };
        let mut out = BTreeMap::new();
        for (ns, json) in raw {
            out.insert(ns, serde_json::from_str(&json)?);
        }
        Ok(out)
    }

    fn load_session(&self, session_id: &str) -> Result<Option<SessionSnapshot>> {
        let json: Option<String> = {
            let conn = self.conn.lock().map_err(|_| poisoned())?;
            let mut stmt = conn
                .prepare_cached("SELECT snapshot_json FROM sessions WHERE session_id = ?")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            stmt.query_row(params![session_id], |row| row.get(0))
                .optional()
                .map_err(|e| AgentError::Storage(e.to_string()))?
        };
        match json {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    fn save_session(&self, session: &SessionSnapshot) -> Result<()> {
        let updated_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        #[derive(serde::Serialize)]
        struct SnapshotRef<'a> {
            session_id: &'a str,
            messages: &'a [crate::contracts::Message],
            version: u64,
            updated_at_ms: u64,
        }
        on_locked(|| {
            let mut conn = self.conn.lock().map_err(|_| poisoned())?;
            let tx = conn.transaction().map_err(|e| AgentError::Storage(e.to_string()))?;
            // 用 SQLite json_extract 直接取 version，避免整份 SessionSnapshot 反序列化与消息深拷贝。
            let prev_ver: Option<i64> = tx
                .prepare_cached("SELECT CAST(json_extract(snapshot_json, '$.version') AS INTEGER) FROM sessions WHERE session_id = ?")
                .map_err(|e| AgentError::Storage(e.to_string()))?
                .query_row(params![session.session_id], |row| row.get(0))
                .optional()
                .map_err(|e| AgentError::Storage(e.to_string()))?
                .flatten();
            let version = prev_ver.unwrap_or(0).max(0) as u64 + 1;
            let json = serde_json::to_string(&SnapshotRef {
                session_id: &session.session_id,
                messages: &session.messages,
                version,
                updated_at_ms,
            })?;
            tx.prepare_cached(
                "INSERT INTO sessions (session_id, snapshot_json) VALUES (?, ?)
                 ON CONFLICT(session_id) DO UPDATE SET
                   snapshot_json = excluded.snapshot_json,
                   updated_at = datetime('now')",
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?
            .execute(params![session.session_id, json])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
            tx.commit().map_err(|e| AgentError::Storage(e.to_string()))?;
            Ok(())
        })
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
            output_retries: 0,
            used_tokens: 0,
            used_cost_micros: 0,
            started_at_ms: 0,
            continue_session: false,
            state_version: crate::contracts::RUN_STATE_VERSION,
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

    #[test]
    fn session_snapshot_roundtrips_and_versions_increment() {
        let dir = std::env::temp_dir().join(format!("sqlite-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db_path = dir.join("session.db");
        let store = SqliteStateStore::new(&db_path).unwrap();
        let snap = |messages: Vec<crate::contracts::Message>| SessionSnapshot {
            session_id: "s-session".into(),
            messages,
            version: 0,
            updated_at_ms: 0,
        };
        store.save_session(&snap(vec![crate::contracts::Message::user("one")])).unwrap();
        let first = store.load_session("s-session").unwrap().unwrap();
        assert_eq!(first.version, 1);
        assert_eq!(first.messages[0].content, "one");

        store.save_session(&snap(vec![
            crate::contracts::Message::user("one"),
            crate::contracts::Message::assistant("two"),
        ])).unwrap();
        let reopened = SqliteStateStore::new(&db_path).unwrap();
        let second = reopened.load_session("s-session").unwrap().unwrap();
        assert_eq!(second.version, 2);
        assert_eq!(second.messages.len(), 2);
        assert!(reopened.load_session("missing").unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn blob_journal_round_trip_and_touch() {
        let dir = std::env::temp_dir().join(format!("akit-sqlite-blob-{}-{:?}",
            std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStateStore::new(dir.join("state.db")).unwrap();
        store.blob_touch(&["b-1".into(), "b-2".into()], 1000).unwrap();
        store.blob_touch(&["b-1".into()], 2000).unwrap();
        let journal = store.blob_journal().unwrap();
        assert_eq!(journal.len(), 2);
        assert!(journal.contains(&("b-1".into(), 2000)));
        assert!(journal.contains(&("b-2".into(), 1000)));
        std::fs::remove_dir_all(&dir).ok();
    }

}

#[cfg(test)]
mod run_index_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn run_index_upsert_status_and_event_retention() {
        let dir = std::env::temp_dir().join(format!(
            "idx-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStateStore::new(dir.join("log.db")).unwrap();

        store.upsert_run_index("r-1", "s-1", "default", "running", None).unwrap();
        // 检查点保存是 run_index 的权威更新方式（R17.1 起事件线程不再写状态）
        store.upsert_run_index("r-1", "s-1", "default", "finished", None).unwrap();
        let rows = store.list_indexed_runs("s-1").unwrap();
        assert_eq!(rows, vec![("r-1".into(), "finished".into(), None)]);

        // 重启/恢复后重写：保留已有 steps，覆盖状态
        store.upsert_run_index("r-1", "s-1", "default", "failed", Some(7)).unwrap();
        let rows = store.list_indexed_runs("s-1").unwrap();
        assert_eq!(rows[0].1, "failed");
        assert_eq!(rows[0].2, Some(7));

        // 保留期修剪：cutoff 晚于写入时刻 → 行被删
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
        assert_eq!(store.delete_run_index_before(now + 1000).unwrap(), 1);
        assert!(store.list_indexed_runs("s-1").unwrap().is_empty());

        // 事件保留期修剪
        store.save_event("r-1", &json!({"type": "run_started"})).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
        assert_eq!(store.delete_events_before(now + 1000).unwrap(), 1);
        assert!(store.load_events("r-1").unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn blob_refs_prune_and_journal_health_baseline() {
        let dir = std::env::temp_dir().join(format!(
            "prune-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStateStore::new(dir.join("log.db")).unwrap();
        assert_eq!(store.journal_health(), (0, 0), "初始无写失败");

        store.blob_touch(&["b-old".into(), "b-fresh".into()], 1_000).unwrap();
        store.blob_touch(&["b-fresh".into()], 10_000).unwrap();
        // 修剪窗口外的旧行；仍在窗口内的保留
        assert_eq!(store.prune_blob_refs(5_000).unwrap(), 1);
        let journal = store.blob_journal().unwrap();
        assert_eq!(journal, vec![("b-fresh".into(), 10_000)]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_events_batch_persists_in_order() {
        let dir = std::env::temp_dir().join(format!(
            "batch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = SqliteStateStore::new(dir.join("batch.db")).unwrap();
        let batch = vec![
            ("r-1".into(), r#"{"type":"run_started","run_id":"r-1"}"#.into()),
            ("r-1".into(), r#"{"type":"run_finished","run_id":"r-1"}"#.into()),
        ];
        store.save_events_batch(&batch).unwrap();
        let loaded = store.load_events("r-1").unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0]["type"], "run_started");
        assert_eq!(loaded[1]["type"], "run_finished");
        std::fs::remove_dir_all(&dir).ok();
    }
}
