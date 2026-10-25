use std::collections::BTreeMap;

use serde_json::Value;

use crate::contracts::model::RunState;
use crate::error::Result;

/// 状态的持久化后端。状态本身由引擎持有（见 `engine::state`），这里只管存取。
pub trait StateStore: Send + Sync {
    /// 类型自省(GC 需要区分后端)。默认 None——仅需要后端特定能力的实现覆盖。
    fn as_any(&self) -> Option<&dyn std::any::Any> { None }

    fn save_run(&self, state: &RunState) -> Result<()>;
    fn load_run(&self, run_id: &str) -> Result<Option<RunState>>;
    fn save_scratch(&self, session_id: &str, scratch: &BTreeMap<String, Value>) -> Result<()>;
    fn load_scratch(&self, session_id: &str) -> Result<BTreeMap<String, Value>>;
}
