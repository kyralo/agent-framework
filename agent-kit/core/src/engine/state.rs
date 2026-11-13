//! 状态归引擎：运行状态、检查点、会话草稿区都由引擎持有，持久化后端（`StateStore`）可替换。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::contracts::{RunState, StateStore};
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

pub struct StateManager {
    store: Arc<dyn StateStore>,
    /// sqlite 后端时的直引(GC 等需要后端特定能力;其他后端 None)。
    sqlite: Option<Arc<crate::defaults::SqliteStateStore>>,
}

impl StateManager {
    /// sqlite 直引版构造(装配侧已知后端时用,避免 downcast)。
    pub fn with_sqlite(store: Arc<dyn StateStore>, sqlite: Option<Arc<crate::defaults::SqliteStateStore>>) -> Self {
        StateManager { store, sqlite }
    }

    pub fn new(store: Arc<dyn StateStore>) -> Self {
        // sqlite 直引:仅当传入的就是 SqliteStateStore 时保留。
        let sqlite = store
            .as_ref()
            .as_any()
            .and_then(|a| a.downcast_ref::<Arc<crate::defaults::SqliteStateStore>>())
            .cloned();
        StateManager { store, sqlite }
    }

    /// sqlite 后端直引(GC 扫引用);其他后端 None。
    pub fn sqlite(&self) -> Option<&Arc<crate::defaults::SqliteStateStore>> {
        self.sqlite.as_ref()
    }

    /// 检查点：整份运行状态落盘。每次状态机迁移调用一次。
    /// 顺带刷新 blob 引用日志（远端模式 GC 的存活依据；本地模式 GC 直接扫活跃 RunState，无此需要）。
    pub fn save(&self, state: &RunState) -> Result<()> {
        let res = self.store.save_run(state);
        if let Some(sql) = &self.sqlite {
            let refs = crate::engine::blobs::BlobStore::refs_in_state(state);
            if !refs.is_empty() {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let _ = sql.blob_touch(&refs, now);
            }
        }
        res
    }

    pub fn load(&self, run_id: &str) -> Result<Option<RunState>> {
        self.store.load_run(run_id)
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
