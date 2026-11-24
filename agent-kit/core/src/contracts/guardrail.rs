//! Guardrail 契约：输入/模型输出/工具参数/工具结果的内容策略。
//!
//! 与 `Hook` 的区别：Hook 是观测/插桩（故障 fail-open），Guardrail 是安全策略——
//! **任何检查错误都按拒绝处理（fail-closed）**，且多个实现并行执行（一个拒绝即拒绝）。
//! 引擎在四个阶段调用：
//! - `Input`：用户输入进入运行前（拒绝则 run 不启动）
//! - `LlmOutput`：模型响应写入历史/触发工具前（可拒绝整个 run）
//! - `ToolArgs`：工具执行前（拒绝则返回错误结果，run 继续）
//! - `ToolResult`：工具返回后（拒绝则结果替换为错误，run 继续）

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contracts::model::CallCtx;
use crate::error::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailStage {
    Input,
    LlmOutput,
    ToolArgs,
    ToolResult,
}

impl GuardrailStage {
    pub fn as_str(self) -> &'static str {
        match self {
            GuardrailStage::Input => "input",
            GuardrailStage::LlmOutput => "llm_output",
            GuardrailStage::ToolArgs => "tool_args",
            GuardrailStage::ToolResult => "tool_result",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "input" => Some(Self::Input),
            "llm_output" => Some(Self::LlmOutput),
            "tool_args" => Some(Self::ToolArgs),
            "tool_result" => Some(Self::ToolResult),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardrailVerdict {
    Allow,
    Block { reason: String },
}

/// 一个 guardrail 实现。`check` 返回 `Err` 同样视为拒绝（fail-closed）。
pub trait Guardrail: Send + Sync {
    fn name(&self) -> &str;
    /// `payload` 的形状按阶段固定（见模块文档），扩展实现只应读取自己需要的字段。
    fn check(&self, ctx: &CallCtx, stage: GuardrailStage, payload: &Value) -> Result<GuardrailVerdict>;
}
