//! 状态归引擎：运行状态、检查点、会话草稿区都由引擎持有，持久化后端（`StateStore`）可替换。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::contracts::{RunState, SessionSnapshot, StateStore};
use crate::error::{AgentError, Result};

/// 每个命名空间序列化后的大小上限。
pub const MAX_NAMESPACE_BYTES: usize = 64 * 1024;
/// 每个会话最多多少个命名空间。
pub const MAX_NAMESPACES: usize = 32;

static COUNTER: AtomicU64 = AtomicU64::new(1);

/// 进程内唯一的 id：`<前缀>-<纳秒十六进制>-<序号>`。
pub fn new_id(prefix: &str) -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{prefix}-{nanos:x}-{}", COUNTER.fetch_add(1, Ordering::SeqCst))
}

/// RunStatus → run_index 状态串（与事件订阅侧写入的取值一致）。
fn poisoned_idx() -> AgentError {
    AgentError::Storage("state manager index map poisoned".to_string())
}

fn status_str(s: &crate::contracts::RunStatus) -> &'static str {
    use crate::contracts::RunStatus::*;
    match s {
        Running => "running",
        Suspended => "suspended",
        Finished => "finished",
        Failed => "failed",
    }
}

pub struct StateManager {
    store: Arc<dyn StateStore>,
    /// sqlite 后端时的直引(GC 等需要后端特定能力;其他后端 None)。
    sqlite: Option<Arc<crate::defaults::SqliteStateStore>>,
    /// run_index 去重：上次写入的 (steps, status)——同一步内多次游标迁移
    /// 产生的检查点共享同一 (steps,status)，跳过重复写。
    last_index: Mutex<HashMap<String, (u32, &'static str)>>,
    /// 串行化 scratch_put 的读-改-写，防止并发写入不同 namespace 时后写覆盖前写。
    scratch_lock: Mutex<()>,
}

impl StateManager {
    /// sqlite 直引版构造(装配侧已知后端时用,避免 downcast)。
    pub fn with_sqlite(store: Arc<dyn StateStore>, sqlite: Option<Arc<crate::defaults::SqliteStateStore>>) -> Self {
        StateManager {
            store,
            sqlite,
            last_index: Mutex::new(HashMap::new()),
            scratch_lock: Mutex::new(()),
        }
    }

    pub fn new(store: Arc<dyn StateStore>) -> Self {
        // sqlite 直引:仅当传入的就是 SqliteStateStore 时保留。
        let sqlite = store
            .as_ref()
            .as_any()
            .and_then(|a| a.downcast_ref::<Arc<crate::defaults::SqliteStateStore>>())
            .cloned();
        StateManager {
            store,
            sqlite,
            last_index: Mutex::new(HashMap::new()),
            scratch_lock: Mutex::new(()),
        }
    }

    /// sqlite 后端直引(GC 扫引用);其他后端 None。
    pub fn sqlite(&self) -> Option<&Arc<crate::defaults::SqliteStateStore>> {
        self.sqlite.as_ref()
    }

    /// 检查点：整份运行状态落盘。每次状态机迁移调用一次。
    /// 顺带刷新 blob 引用日志（GC 存活依据，全后端）与 run_index 镜像（状态/步数）。
    pub fn save(&self, state: &RunState) -> Result<()> {
        let res = self.store.save_run(state);
        if let Some(sql) = &self.sqlite {
            let refs = crate::engine::blobs::BlobStore::refs_in_state(state);
            if !refs.is_empty() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                if let Err(e) = sql.blob_touch(&refs, now) {
                    // 写失败会让 journal 落后于真实引用——GC 的健康守卫据此保守跳过
                    // 删除；这里必须告警而不是静默（无声失败曾是数据丢失的成因之一）。
                    crate::elog!("[state] WARNING: blob journal write failed: {e} — GC 将保守跳过删除");
                }
            }
            // run_index 镜像：状态/步数随检查点同步（inspect --session 全后端可用）；
            // 同一步内的多次迁移 (steps,status) 不变——去重跳过重复写。
            let index_key = (state.steps, status_str(&state.status));
            let changed = {
                let mut last = self.last_index.lock().map_err(|_| poisoned_idx())?;
                let changed = last.insert(state.run_id.clone(), index_key) != Some(index_key);
                // 终态后不再有检查点：移除条目，避免长驻进程按历史 run 数无限增长。
                if matches!(state.status, crate::contracts::RunStatus::Finished | crate::contracts::RunStatus::Failed) {
                    last.remove(&state.run_id);
                }
                changed
            };
            if changed {
                let _ = sql.upsert_run_index(
                    &state.run_id,
                    &state.session_id,
                    &state.profile,
                    status_str(&state.status),
                    Some(state.steps),
                );
            }
        }
        res
    }

    pub fn load(&self, run_id: &str) -> Result<Option<RunState>> {
        match self.store.load_run(run_id)? {
            None => Ok(None),
            Some(st) if st.state_version > crate::contracts::RUN_STATE_VERSION => Err(AgentError::Storage(format!(
                "checkpoint '{run_id}' was written with state_version {} (this engine supports <= {}); refusing to load",
                st.state_version,
                crate::contracts::RUN_STATE_VERSION
            ))),
            Some(st) => Ok(Some(st)),
        }
    }

    /// 后端是否支持跨 run 会话历史。
    pub fn supports_sessions(&self) -> bool {
        self.store.supports_sessions()
    }

    /// 跨 run 的会话历史：引擎只负责读写，消息内容不解释。
    pub fn load_session(&self, session_id: &str) -> Result<Option<SessionSnapshot>> {
        self.store.load_session(session_id)
    }

    pub fn save_session(&self, snapshot: &SessionSnapshot) -> Result<()> {
        self.store.save_session(snapshot)
    }

    /// 会话草稿区：扩展实现的外循环把自己的状态存在这里，引擎不解释内容，只限制大小。
    pub fn scratch_put(&self, session_id: &str, namespace: &str, value: Value) -> Result<()> {
        if namespace.trim().is_empty() {
            return Err(AgentError::Storage("scratch namespace must not be empty".to_string()));
        }
        let size = serde_json::to_vec(&value)?.len();
        if size > MAX_NAMESPACE_BYTES {
            return Err(AgentError::Storage(format!(
                "scratch namespace '{namespace}' is {size} bytes, limit is {MAX_NAMESPACE_BYTES}"
            )));
        }
        let _guard = self
            .scratch_lock
            .lock()
            .map_err(|_| AgentError::Storage("scratch lock poisoned".to_string()))?;
        let mut all = self.store.load_scratch(session_id)?;
        if !all.contains_key(namespace) && all.len() >= MAX_NAMESPACES {
            return Err(AgentError::Storage(format!("session already has {MAX_NAMESPACES} scratch namespaces")));
        }
        all.insert(namespace.to_string(), value);
        self.store.save_scratch(session_id, &all)
    }

    pub fn scratch_get(&self, session_id: &str, namespace: &str) -> Result<Option<Value>> {
        Ok(self.store.load_scratch(session_id)?.get(namespace).cloned())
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

    /// 回归：blob 引用日志（journal）曾只在内置 sqlite 后端接线——file/in_memory/
    /// remote 后端下 GC 启动时引用集合为空，会把全部溢盘文件当孤儿删除。
    /// 修复后 StateManager 始终持有本地日志库直引，任何后端的 save 都刷新 journal。
    #[test]
    fn save_touches_blob_journal_even_for_non_sqlite_backends() {
        let dir = std::env::temp_dir().join(format!(
            "sm-journal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sqlite = Arc::new(crate::defaults::SqliteStateStore::new(dir.join("log.db")).unwrap());
        let sm = StateManager::with_sqlite(
            Arc::new(crate::defaults::InMemoryStateStore::new()),
            Some(sqlite.clone()),
        );

        let mut st = state("r-1", 1);
        st.messages[0].content = "tool result too large; stored as reference b-0123456789abcdef; read it".into();
        sm.save(&st).unwrap();

        let journal = sqlite.blob_journal().unwrap();
        assert!(
            journal.iter().any(|(id, _)| id == "b-0123456789abcdef"),
            "save 必须刷新 blob 引用日志（任何检查点后端）: {journal:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_upserts_run_index_with_steps_and_status() {
        let dir = std::env::temp_dir().join(format!(
            "sm-idx-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sqlite = Arc::new(crate::defaults::SqliteStateStore::new(dir.join("log.db")).unwrap());
        let sm = StateManager::with_sqlite(
            Arc::new(crate::defaults::InMemoryStateStore::new()),
            Some(sqlite.clone()),
        );

        let st = state("r-1", 3);
        sm.save(&st).unwrap();
        let rows = sqlite.list_indexed_runs("s-1").unwrap();
        assert_eq!(rows, vec![("r-1".into(), "running".into(), Some(3))], "检查点必须同步 run_index 的步数与状态");

        let mut done = state("r-1", 5);
        done.status = crate::contracts::RunStatus::Finished;
        sm.save(&done).unwrap();
        let rows = sqlite.list_indexed_runs("s-1").unwrap();
        assert_eq!(rows, vec![("r-1".into(), "finished".into(), Some(5))], "终态检查点覆盖 run_index");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_rejects_checkpoints_from_newer_state_versions() {
        let mut st = state("r-2", 1);
        st.state_version = crate::contracts::RUN_STATE_VERSION + 1;
        let sm = StateManager::new(Arc::new(crate::defaults::InMemoryStateStore::new()));
        sm.save(&st).unwrap();
        let err = sm.load("r-2").unwrap_err().to_string();
        assert!(err.contains("state_version"), "{err}");
    }

    #[test]
    fn legacy_checkpoint_without_version_field_loads_as_current() {
        let st = state("r-3", 2);
        let mut v = serde_json::to_value(&st).unwrap();
        v.as_object_mut().unwrap().remove("state_version");
        let parsed: RunState = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.state_version, crate::contracts::RUN_STATE_VERSION);

        // 序列化往返：新检查点带版本号
        let round: serde_json::Value = serde_json::to_value(state("r-4", 0)).unwrap();
        assert_eq!(round["state_version"], crate::contracts::RUN_STATE_VERSION);
    }
}
