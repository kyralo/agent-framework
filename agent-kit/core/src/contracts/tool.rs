use serde_json::Value;

use crate::contracts::model::{CallCtx, ToolResult, ToolSpec};
use crate::error::Result;

/// 工具。多实现槽位：内置工具与各扩展注册的工具并存，名字不能冲突。
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn invoke(&self, ctx: &CallCtx, args: &Value) -> Result<ToolResult>;
    /// 工具内部是否已自行强制执行 `spec.timeout_ms`（如远端管线工具、MCP 工具）。
    /// 返回 `true` 时引擎不再额外派生监控线程包裹 `invoke`，消除热路径线程创建与参数克隆。
    fn manages_timeout(&self) -> bool {
        false
    }
}
