use std::collections::BTreeMap;

use serde_json::Value;

use crate::contracts::model::{RunState, SessionSnapshot};
use crate::error::{AgentError, Result};

/// 状态的持久化后端。状态本身由引擎持有（见 `engine::state`），这里只管存取。
pub trait StateStore: Send + Sync {
    /// 类型自省(GC 需要区分后端)。默认 None——仅需要后端特定能力的实现覆盖。
    fn as_any(&self) -> Option<&dyn std::any::Any> { None }

    fn save_run(&self, state: &RunState) -> Result<()>;
    fn load_run(&self, run_id: &str) -> Result<Option<RunState>>;
    fn save_scratch(&self, session_id: &str, scratch: &BTreeMap<String, Value>) -> Result<()>;
    fn load_scratch(&self, session_id: &str) -> Result<BTreeMap<String, Value>>;

    /// 后端是否支持跨 run 会话历史。默认 false——`continue_session=true` 在启动前
    /// 直接报错，避免跑完一整轮才发现历史写不回去。
    fn supports_sessions(&self) -> bool {
        false
    }

    /// 加载跨 run 的会话历史。默认返回 None（不支持的后端由 `supports_sessions` 兜底）。
    fn load_session(&self, _session_id: &str) -> Result<Option<SessionSnapshot>> {
        Ok(None)
    }

    /// 保存跨 run 的会话历史。默认返回明确错误——`continue_session=true` 时
    /// 引擎 fail-closed，避免"看起来持久化了、实际每轮都丢历史"的静默错误。
    fn save_session(&self, _session: &SessionSnapshot) -> Result<()> {
        Err(AgentError::Storage(
            "session store is not supported by this state_store".to_string(),
        ))
    }
}
