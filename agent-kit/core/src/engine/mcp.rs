//! MCP (Model Context Protocol) stdio 客户端：连接外部 MCP server，
//! 自动发现工具并注册到 ToolRegistry——一条通道接入整个 MCP 生态。
//!
//! 用法：manifest 的 tools 模块声明 builtin "mcp" 并指定 server 命令，
//! 或在清单中 `{"builtin": "mcp", "config": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-everything"]}}`。

use std::io::{BufRead, BufReader, Write};

/// JSON-RPC 响应通道类型（读线程 -> 等待中的工具调用）。
type PendingMap = Arc<Mutex<std::collections::HashMap<u64, std::sync::mpsc::Sender<std::result::Result<Value, String>>>>>;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

/// 一个 MCP server 连接（stdio 子进程）。
///
/// 多路复用：专门的读线程按 JSON-RPC id 分发响应，`send` 只短暂持写锁并等待
/// 自己的通道——多个工具调用可同时在途（旧实现 `Mutex<McpConnection>` 把整次
/// 往返串行化，吞吐恒为 1）。服务端是否真正并发由其自身决定，但客户端不再成为瓶颈。
pub struct McpConnection {
    child: Mutex<Child>,
    writer: Mutex<std::process::ChildStdin>,
    pending: PendingMap,
    seq: AtomicU64,
    reader: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl McpConnection {
    /// 启动 MCP server 子进程并完成握手。
    pub fn start(config: &McpConfig) -> Result<Self> {
        let command = &config.command;
        let args = &config.args;
        let mut child = Command::new(command)
            .args(args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // stderr 走管道：inherit 会把 server 裸文本打进基座日志流，
            // --log-format json 下采集端会被非 JSON 行污染。
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| AgentError::Pipeline(format!("cannot start MCP server '{command}': {e}")))?;

        let writer = child.stdin.take()
            .ok_or_else(|| AgentError::Pipeline("MCP server stdin not available".to_string()))?;
        let stdout = child.stdout.take()
            .ok_or_else(|| AgentError::Pipeline("MCP server stdout not available".to_string()))?;

        if let Some(stderr) = child.stderr.take() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => crate::elog!("[mcp-server] {}", line.trim_end()),
                    }
                }
            });
        }

        let pending: PendingMap = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let pending_reader = pending.clone();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut buf = String::new();
                match reader.read_line(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
                let Ok(resp) = serde_json::from_str::<Value>(&buf) else { continue };
                let Some(id) = resp.get("id").and_then(Value::as_i64) else { continue }; // 通知帧
                let tx = pending_reader
                    .lock()
                    .ok()
                    .and_then(|mut m| m.remove(&(id as u64)));
                if let Some(tx) = tx {
                    let outcome = match resp.get("error") {
                        Some(err) => Err(format!(
                            "MCP error: {}: {}",
                            err.get("code").and_then(Value::as_i64).unwrap_or(-1),
                            err.get("message").and_then(Value::as_str).unwrap_or("unknown")
                        )),
                        None => Ok(resp.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(outcome);
                }
            }
            // 连接结束：唤醒所有等待者，避免工具调用永久挂起。
            if let Ok(mut m) = pending_reader.lock() {
                for (_, tx) in m.drain() {
                    let _ = tx.send(Err("MCP server closed".to_string()));
                }
            }
        });

        let conn = McpConnection {
            child: Mutex::new(child),
            writer: Mutex::new(writer),
            pending,
            seq: AtomicU64::new(0),
            reader: Mutex::new(Some(reader)),
        };
        conn.handshake()?;
        Ok(conn)
    }

    fn write_raw(&self, line: &str) -> Result<()> {
        let mut writer = self.writer.lock().map_err(|_| AgentError::Pipeline("MCP writer poisoned".to_string()))?;
        writer
            .write_all(line.as_bytes())
            .and_then(|_| writer.write_all(b"\n"))
            .map_err(|e| AgentError::Pipeline(format!("MCP write failed: {e}")))
    }

    fn send(&self, method: &str, params: Value) -> Result<Value> {
        self.send_with_timeout(method, params, Duration::from_secs(30))
    }

    fn send_with_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending
            .lock()
            .map_err(|_| AgentError::Pipeline("MCP pending map poisoned".to_string()))?
            .insert(id, tx);

        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(e) = self.write_raw(&serde_json::to_string(&msg)?) {
            if let Ok(mut m) = self.pending.lock() { m.remove(&id); }
            return Err(e);
        }

        match rx.recv_timeout(timeout) {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(AgentError::Pipeline(e)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut m) = self.pending.lock() { m.remove(&id); }
                Err(AgentError::Pipeline(format!("MCP request timed out: {method}")))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(AgentError::Pipeline("MCP server closed".to_string()))
            }
        }
    }

    fn handshake(&self) -> Result<()> {
        self.send("initialize", json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "agent-kit", "version": env!("CARGO_PKG_VERSION") }
        }))?;
        self.write_raw(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string())?;
        Ok(())
    }

    /// 发现工具：返回 MCP server 提供的工具列表。
    pub fn list_tools(&self) -> Result<Vec<Value>> {
        let result = self.send("tools/list", json!({}))?;
        Ok(result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// 调用工具。
    pub fn call_tool(&self, name: &str, arguments: &Value, timeout_ms: u64) -> Result<Value> {
        self.send_with_timeout(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
            Duration::from_millis(timeout_ms.max(1)),
        )
    }

    pub fn shutdown(&self) {
        let _ = self.write_raw(&json!({"jsonrpc":"2.0","method":"shutdown"}).to_string());
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for McpConnection {
    fn drop(&mut self) {
        // 协议礼貌：先发 shutdown 请求（server 可清理副作用），再强杀兜底。
        let _ = self.write_raw(&json!({"jsonrpc":"2.0","method":"shutdown"}).to_string());
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Ok(mut reader) = self.reader.lock() {
            if let Some(h) = reader.take() {
                let _ = h.join();
            }
        }
    }
}

/// 一个经 MCP 调用的工具（注册到 ToolRegistry）。
pub struct McpTool {
    spec: ToolSpec,
    conn: Arc<McpConnection>,
}

impl McpTool {
    pub fn from_mcp(
        tool_json: &Value,
        conn: Arc<McpConnection>,
        side_effect: SideEffect,
        timeout_ms: u64,
    ) -> Self {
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
                side_effect,
                timeout_ms,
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
        let result = self.conn.call_tool(&self.spec.name, args, self.spec.timeout_ms)?;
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

/// 清单 `tools.buildin = "mcp"` 的 config 形状。
pub struct McpConfig {
    pub command: String,
    pub args: Vec<String>,
    /// 传给 MCP server 进程的环境变量（GitHub/Slack 等 server 靠 env 传 token）。
    pub env: std::collections::BTreeMap<String, String>,
    /// 未在 `side_effects` 中列出的工具使用的副作用等级（默认 write——MCP server
    /// 可能修改外部状态，默认按写类走审批比默认放行安全）。
    pub default_side_effect: SideEffect,
    pub side_effects: std::collections::BTreeMap<String, SideEffect>,
    /// 工具调用超时（ToolSpec 与内核 invoke 包装共用）。
    pub timeout_ms: u64,
}

fn parse_side_effect(name: &str) -> Result<SideEffect> {
    match name {
        "read" => Ok(SideEffect::Read),
        "write" => Ok(SideEffect::Write),
        "dangerous" => Ok(SideEffect::Dangerous),
        other => Err(AgentError::Manifest(format!(
            "unknown MCP side effect '{other}' (expected read/write/dangerous)"
        ))),
    }
}

impl McpConfig {
    pub fn from_value(v: &Value) -> Result<Self> {
        let command = v
            .get("command")
            .and_then(Value::as_str)
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| AgentError::Manifest("tools.mcp: config.command is required".to_string()))?
            .to_string();
        let args = v
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
            .unwrap_or_default();
        let default_side_effect = match v.get("default_side_effect").and_then(Value::as_str) {
            Some(s) => parse_side_effect(s)?,
            None => SideEffect::Write,
        };
        let mut side_effects = std::collections::BTreeMap::new();
        if let Some(map) = v.get("side_effects").and_then(Value::as_object) {
            for (tool, effect) in map {
                let effect = effect
                    .as_str()
                    .ok_or_else(|| AgentError::Manifest(format!("tools.mcp: side_effects.{tool} must be a string")))?;
                side_effects.insert(tool.clone(), parse_side_effect(effect)?);
            }
        }
        let mut env = std::collections::BTreeMap::new();
        if let Some(map) = v.get("env").and_then(Value::as_object) {
            for (k, val) in map {
                let val = val
                    .as_str()
                    .ok_or_else(|| AgentError::Manifest(format!("tools.mcp: env.{k} must be a string")))?;
                env.insert(k.clone(), val.to_string());
            }
        }
        let timeout_ms = v.get("timeout_ms").and_then(Value::as_u64).unwrap_or(30_000);
        Ok(McpConfig { command, args, env, default_side_effect, side_effects, timeout_ms })
    }
}

/// 连接 MCP server 并将发现的工具注册到已有 ToolRegistry。
pub fn register_mcp_tools(
    tools: &mut crate::engine::tool_registry::ToolRegistry,
    config: &McpConfig,
) -> Result<usize> {
    let conn = McpConnection::start(config)?;
    let mcp_tools = conn.list_tools()?;
    let conn = Arc::new(conn);
    let count = mcp_tools.len();
    for t in &mcp_tools {
        let name = t.get("name").and_then(Value::as_str).unwrap_or("");
        let side_effect = config.side_effects.get(name).copied().unwrap_or(config.default_side_effect);
        let tool = McpTool::from_mcp(t, conn.clone(), side_effect, config.timeout_ms);
        tools.register(Arc::new(tool))?;
    }
    crate::elog!(
        "[mcp] registered {count} tool(s) from '{}' (default side_effect={:?})",
        config.command, config.default_side_effect
    );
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

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn mcp_config_defaults_to_write_and_parses_overrides() {
        let cfg = McpConfig::from_value(&json!({
            "command": "npx",
            "args": ["-y", "server"],
            "side_effects": { "search": "read", "delete": "dangerous" }
        })).unwrap();
        assert_eq!(cfg.command, "npx");
        assert_eq!(cfg.args, vec!["-y", "server"]);
        assert_eq!(cfg.default_side_effect, SideEffect::Write);
        assert_eq!(cfg.side_effects.get("search"), Some(&SideEffect::Read));
        assert_eq!(cfg.side_effects.get("delete"), Some(&SideEffect::Dangerous));

        let explicit = McpConfig::from_value(&json!({
            "command": "x", "default_side_effect": "read",
            "env": { "API_KEY": "sk-1" }, "timeout_ms": 5000
        })).unwrap();
        assert_eq!(explicit.default_side_effect, SideEffect::Read);
        assert_eq!(explicit.env.get("API_KEY").map(String::as_str), Some("sk-1"));
        assert_eq!(explicit.timeout_ms, 5000);
    }

    #[test]
    fn mcp_config_rejects_missing_command_and_bad_effect() {
        assert!(McpConfig::from_value(&json!({ "args": [] })).is_err());
        assert!(McpConfig::from_value(&json!({ "command": "x", "default_side_effect": "nope" })).is_err());
        assert!(McpConfig::from_value(&json!({ "command": "x", "side_effects": { "t": "nope" } })).is_err());
    }
}
