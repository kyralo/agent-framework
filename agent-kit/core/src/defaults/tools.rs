use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::Result;

/// 返回当前 Unix 时间（秒）。只读、无参数。
pub struct ClockTool;

impl Tool for ClockTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "clock".to_string(),
            description: "Return the current unix time in seconds.".to_string(),
            parameters: json!({ "type": "object", "properties": {} }),
            side_effect: SideEffect::Read,
            timeout_ms: 1000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, _args: &Value) -> Result<ToolResult> {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        Ok(ToolResult::ok(format!("unix_time={secs}")))
    }
}
