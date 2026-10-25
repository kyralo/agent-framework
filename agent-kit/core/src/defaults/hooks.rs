use crate::contracts::{CallCtx, Hook, ToolCall, ToolResult};
use crate::error::Result;

/// 只记录日志。
pub struct LoggingHook;

impl Hook for LoggingHook {
    fn name(&self) -> &str {
        "logging"
    }

    fn before_tool(&self, ctx: &CallCtx, call: &ToolCall) -> Result<()> {
        eprintln!("[hook run {}] before {} {}", ctx.run_id, call.name, call.arguments);
        Ok(())
    }

    fn after_tool(&self, ctx: &CallCtx, call: &ToolCall, result: &ToolResult) {
        eprintln!("[hook run {}] after {} is_error={}", ctx.run_id, call.name, result.is_error);
    }
}
