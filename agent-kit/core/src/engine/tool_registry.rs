use std::collections::BTreeMap;
use std::sync::Arc;

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};
use serde_json::Value;

/// 多实现槽位：内置工具与各插件注册的工具并存，名字不允许冲突。
///
/// `Clone` 供异步 delegate 复制运行时（Arc 共享同一批工具实例）。
#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) -> Result<()> {
        let name = tool.spec().name;
        if name.trim().is_empty() {
            return Err(AgentError::Tool("tool name must not be empty".to_string()));
        }
        if name == crate::engine::run_loop::DELEGATE {
            return Err(AgentError::Tool(format!("tool name '{name}' is reserved by the engine")));
        }
        if self.tools.contains_key(&name) {
            return Err(AgentError::Tool(format!("duplicate tool name '{name}'")));
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec()).collect()
    }
}

// ---------------------------------------------------------------- tool_detail(§4.4 索引模式配套)

/// 索引模式的取详情工具:工具数超阈值时请求只带 name+一行描述,
/// 模型经此工具按名取完整参数 schema——"搜索→查看→调用"三步的最后一块。
pub struct ToolDetailTool {
    /// 装配时的完整 spec 快照(注册表在装配后不再变更——快照即真相)。
    pub specs: Vec<ToolSpec>,
}

impl Tool for ToolDetailTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "tool_detail".to_string(),
            description: "Get the full parameter schema of a tool. When tool descriptions end with '(use tool_detail for full parameters)', call this before invoking that tool.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "Tool name from the index" } },
                "required": ["name"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 2000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() || name == "tool_detail" {
            return Ok(ToolResult::error("missing required argument: name"));
        }
        match self.specs.iter().find(|s| s.name == name) {
            Some(spec) => {
                Ok(ToolResult::ok(serde_json::to_string_pretty(&serde_json::json!({
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": spec.parameters,
                    "side_effect": spec.side_effect,
                }))?,))
            }
            None => {
                // 防呆:给最接近的候选(与 file_edit 同哲学)
                let known: Vec<String> = self.specs.iter().map(|s| s.name.clone()).collect();
                // 按字符取前缀：字节切片会在中文工具名上 panic
                let prefix: String = name.chars().take(3).collect();
                let hint = known.iter()
                    .filter(|n| n.contains(&prefix) || name.contains(n.as_str()))
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>();
                Ok(ToolResult::error(format!(
                    "unknown tool '{name}'{}",
                    if hint.is_empty() { String::new() } else { format!("; did you mean: {}?", hint.join(", ")) }
                )))
            }
        }
    }
}
