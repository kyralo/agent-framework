use crate::contracts::{CallCtx, LlmProvider, LlmRequest, LlmResponse, Message, Role, ToolCall};
use crate::error::Result;

/// 不接任何真实模型，行为确定，用来跑通骨架。
///
/// - 最后一条是工具结果 -> 复述结果
/// - 用户文本包含 "time" 且有 `clock` 工具 -> 调 `clock`
/// - 其他 -> 回显
pub struct EchoLlm;

impl LlmProvider for EchoLlm {
    fn name(&self) -> &str {
        "builtin:echo"
    }

    fn complete(&self, _ctx: &CallCtx, req: &LlmRequest) -> Result<LlmResponse> {
        // 跳过尾部注入的状态栏（system role），取最后一条对话消息。
        let last = req.messages.iter().rev().find(|m| m.role != Role::System);
        let message = match last {
            Some(m) if m.role == Role::Tool => Message::assistant(format!("tool result: {}", m.content)),
            Some(m) if m.content.contains("time") && req.tools.iter().any(|t| t.name == "clock") => {
                Message::assistant_tool_calls(vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "clock".to_string(),
                    arguments: serde_json::json!({}),
                }])
            }
            Some(m) => Message::assistant(format!("echo: {}", m.content)),
            None => Message::assistant("echo: (empty)"),
        };
        Ok(LlmResponse { message, total_tokens: 0 })
    }
}
