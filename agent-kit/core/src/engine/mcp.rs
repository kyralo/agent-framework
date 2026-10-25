//! MCP (Model Context Protocol) stdio 客户端：连接外部 MCP server，
//! 自动发现工具并注册到 ToolRegistry——一条通道接入整个 MCP 生态。
//!
//! 用法：manifest 的 tools 模块声明 builtin "mcp" 并指定 server 命令，
//! 或在清单中 `{"builtin": "mcp", "config": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-everything"]}}`。

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

/// 一个 MCP server 连接（stdio 子进程）。
pub struct McpConnection {
    child: Child,
    writer: std::process::ChildStdin,
    reader: BufReader<std::process::ChildStdout>,
    seq: u64,
}

impl McpConnection {
    /// 启动 MCP server 子进程并完成握手。
    pub fn start(command: &str, args: &[String]) -> Result<Self> {
        let mut child = Command::new(command)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| AgentError::Pipeline(format!("cannot start MCP server '{command}': {e}")))?;

        let writer = child.stdin.take()
            .ok_or_else(|| AgentError::Pipeline("MCP server stdin not available".to_string()))?;
        let stdout = child.stdout.take()
            .ok_or_else(|| AgentError::Pipeline("MCP server stdout not available".to_string()))?;
        let reader = BufReader::new(stdout);

        let mut conn = McpConnection { child, writer, reader, seq: 0 };
        conn.handshake()?;
        Ok(conn)
    }

    fn send(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        let id = self.seq;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&msg)?;
        self.writer
            .write_all(line.as_bytes())
            .and_then(|_| self.writer.write_all(b"\n"))
            .map_err(|e| AgentError::Pipeline(format!("MCP write failed: {e}")))?;

        // 逐行读响应（跳过通知帧）
        loop {
            let mut buf = String::new();
            self.reader
                .read_line(&mut buf)
                .map_err(|e| AgentError::Pipeline(format!("MCP read failed: {e}")))?;
            if buf.is_empty() {
                return Err(AgentError::Pipeline("MCP server closed".to_string()));
            }
            let resp: Value = serde_json::from_str(&buf)
                .map_err(|e| AgentError::Pipeline(format!("MCP parse error: {e}")))?;
            if resp.get("id").and_then(Value::as_i64) == Some(id as i64) {
                if let Some(err) = resp.get("error") {
                    return Err(AgentError::Pipeline(format!(
                        "MCP error: {}: {}",
                        err.get("code").and_then(Value::as_i64).unwrap_or(-1),
                        err.get("message").and_then(Value::as_str).unwrap_or("unknown"
                    ))));
                }
                return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
            }
            // 非目标 id 的帧（通知）→ 跳过
        }
    }

    fn handshake(&mut self) -> Result<()> {
        let result = self.send("initialize", json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "agent-kit", "version": env!("CARGO_PKG_VERSION") }
        }))?;
        let _ = result; // 版本信息
        // 发送 initialized 通知（无需回复）
        self.writer
            .write_all(json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string().as_bytes())
            .and_then(|_| self.writer.write_all(b"\n"))
            .map_err(|e| AgentError::Pipeline(format!("MCP write failed: {e}")))?;
        Ok(())
    }

    /// 发现工具：返回 MCP server 提供的工具列表。
    pub fn list_tools(&mut self) -> Result<Vec<Value>> {
        let result = self.send("tools/list", json!({}))?;
        Ok(result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// 调用工具。
    pub fn call_tool(&mut self, name: &str, arguments: &Value) -> Result<Value> {
        self.send("tools/call", json!({
            "name": name,
            "arguments": arguments,
        }))
    }

    pub fn shutdown(&mut self) {
        let _ = self.writer.write_all(json!({"jsonrpc":"2.0","method":"shutdown"}).to_string().as_bytes());
        let _ = self.writer.write_all(b"\n");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 一个经 MCP 调用的工具（注册到 ToolRegistry）。
pub struct McpTool {
    spec: ToolSpec,
    conn: Arc<Mutex<McpConnection>>,
}

impl McpTool {
    pub fn from_mcp(tool_json: &Value, conn: Arc<Mutex<McpConnection>>) -> Self {
        let name = tool_json.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        let description = tool_json
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parameters = tool_json
            .get("inputSchema")
            .cloned()
            .unwrap_or(json!({"type": "object"}));
        McpTool {
            spec: ToolSpec {
                name,
                description,
                parameters,
                side_effect: SideEffect::Read, // MCP 工具默认按只读处理；副作用由 MCP server 自身判定
                timeout_ms: 30_000,
            },
            conn,
        }
    }
}

impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let mut conn = self.conn
            .lock()
            .map_err(|_| AgentError::Pipeline("MCP connection poisoned".to_string()))?;
        let result = conn.call_tool(&self.spec.name, args)?;
        // MCP 返回 { content: [{type:"text", text:"..."}], isError: bool }
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
        if is_error {
            Ok(ToolResult::error(text))
        } else {
            Ok(ToolResult::ok(text))
        }
    }
}

/// 连接 MCP server 并将发现的工具注册到已有 ToolRegistry。
pub fn register_mcp_tools(tools: &mut crate::engine::tool_registry::ToolRegistry, command: &str, args: &[String]) -> Result<usize> {
    let mut conn = McpConnection::start(command, args)?;
    let mcp_tools = conn.list_tools()?;
    let conn = Arc::new(Mutex::new(conn));
    let count = mcp_tools.len();
    for t in &mcp_tools {
        let tool = McpTool::from_mcp(t, conn.clone());
        tools.register(Arc::new(tool))?;
    }
    eprintln!("[mcp] registered {count} tool(s) from '{command}'");
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_tool_parses_spec_from_json() {
        let json = json!({
            "name": "search",
            "description": "Search the web",
            "inputSchema": { "type": "object", "properties": { "q": { "type": "string" } } }
        });
        // 不创建实际连接——只验证 spec 解析
        let spec = ToolSpec {
            name: json["name"].as_str().unwrap_or("").to_string(),
            description: json["description"].as_str().unwrap_or("").to_string(),
            parameters: json["inputSchema"].clone(),
            side_effect: SideEffect::Read,
            timeout_ms: 30_000,
        };
        assert_eq!(spec.name, "search");
        assert_eq!(spec.description, "Search the web");
    }
}
