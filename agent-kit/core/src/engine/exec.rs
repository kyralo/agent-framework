//! run_command：唯一的命令执行入口，经由 Sandbox 槽位。
//!
//! 仅当清单配置 `sandbox.builtin = "local"` 时注册（显式 opt-in）——`deny`（默认）
//! 不注册，"看不见即不可用"。side_effect = Dangerous：read_only 内置策略默认拒绝、
//! RBAC 显式管控（allow/ask）；执行受沙箱超时强杀与输出上限约束。
//! 覆盖面说明：内置文件三件套与 code_search 不走沙箱（fs 操作；git 命令经沙箱路由，见 security-rbac.md）。
//! 工作区：local 内置沙箱时命令自动前置 `cd <workdir> &&`（与文件/coding 工具同一
//! 工作区根）；**远端沙箱扩展不前置**——工作区语义由插件定义。

use std::sync::Arc;

use serde_json::{json, Value};

use crate::contracts::{CallCtx, Sandbox, Tool, ToolResult, ToolSpec};
use crate::error::Result;

pub struct RunCommandTool {
    sandbox: Arc<dyn Sandbox>,
    /// local 沙箱时为 `cd '<workdir>' && `（sh_quote 转义）；远端沙箱为 None。
    cd_prefix: Option<String>,
}

impl RunCommandTool {
    pub fn new(sandbox: Arc<dyn Sandbox>) -> Self {
        RunCommandTool { sandbox, cd_prefix: None }
    }

    /// local 内置沙箱：命令进入配置的工作区根（与文件/coding 工具同一 Workspace）。
    pub fn with_workdir(sandbox: Arc<dyn Sandbox>, ws: &crate::engine::files::Workspace) -> Self {
        RunCommandTool {
            sandbox,
            cd_prefix: Some(format!("cd {} && ", crate::engine::coding::sh_quote(&ws.root.to_string_lossy()))),
        }
    }
}

impl Tool for RunCommandTool {
    fn spec(&self) -> ToolSpec {
        serde_json::from_value(json!({
            "name": "run_command",
            "description": "Run a shell command in the sandbox (hard timeout + output cap). Use for builds, git, scripts. Non-zero exit returns an error result with stdout/stderr.",
            "parameters": {
                "type": "object",
                "properties": { "command": { "type": "string", "description": "Shell command to run" } },
                "required": ["command"]
            },
            "side_effect": "dangerous",
            "timeout_ms": 30000
        }))
        .unwrap()
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let Some(command) = args.get("command").and_then(Value::as_str).map(str::trim).filter(|c| !c.is_empty()) else {
            return Ok(ToolResult::error("run_command requires a non-empty 'command'"));
        };
        let full = match &self.cd_prefix {
            Some(prefix) => format!("{prefix}{command}"),
            None => command.to_string(),
        };
        match self.sandbox.exec(&full) {
            Ok(out) => {
                let mut text = format!("exit_code={}\n", out.exit_code);
                if !out.stdout.trim().is_empty() {
                    text.push_str(&format!("stdout:\n{}\n", out.stdout));
                }
                if !out.stderr.trim().is_empty() {
                    text.push_str(&format!("stderr:\n{}\n", out.stderr));
                }
                Ok(ToolResult {
                    content: text.trim_end().to_string(),
                    is_error: out.exit_code != 0,
                    reference: None,
                    parts: vec![],
                })
            }
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::CallCtx;
    use crate::defaults::LocalSandbox;
    use std::time::Duration;

    fn ctx() -> CallCtx {
        CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] }
    }

    #[test]
    fn run_command_captures_output_and_exit_code() {
        let tool = RunCommandTool::new(Arc::new(LocalSandbox::new(Duration::from_secs(5))));
        let r = tool.invoke(&ctx(), &json!({ "command": "echo hello; echo oops >&2" })).unwrap();
        assert!(!r.is_error);
        assert!(r.content.contains("exit_code=0"), "{}", r.content);
        assert!(r.content.contains("hello"), "{}", r.content);
        assert!(r.content.contains("oops"), "{}", r.content);

        let r2 = tool.invoke(&ctx(), &json!({ "command": "exit 3" })).unwrap();
        assert!(r2.is_error, "{}", r2.content);
        assert!(r2.content.contains("exit_code=3"), "{}", r2.content);
    }

    #[test]
    fn run_command_rejects_empty_command_and_surfaces_sandbox_errors() {
        let tool = RunCommandTool::new(Arc::new(LocalSandbox::new(Duration::from_secs(5))));
        let r = tool.invoke(&ctx(), &json!({ "command": "  " })).unwrap();
        assert!(r.is_error && r.content.contains("non-empty"));

        // 沙箱错误(超时等)转错误结果,不让 run 挂起
        let slow = RunCommandTool::new(Arc::new(LocalSandbox::new(Duration::from_millis(80))));
        let r2 = slow.invoke(&ctx(), &json!({ "command": "sleep 5" })).unwrap();
        assert!(r2.is_error && r2.content.contains("timed out"), "{}", r2.content);
    }
}
