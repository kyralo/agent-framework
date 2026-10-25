use serde_json::Value;

use crate::contracts::model::{CallCtx, ToolResult, ToolSpec};
use crate::error::Result;

/// 工具。多实现槽位：内置工具与各扩展注册的工具并存，名字不能冲突。
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn invoke(&self, ctx: &CallCtx, args: &Value) -> Result<ToolResult>;
}
