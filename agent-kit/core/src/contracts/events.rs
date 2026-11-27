use serde::{Deserialize, Serialize};

use crate::contracts::model::ToolCallDelta;

/// 引擎发布的事件流：UI、日志、评测都订阅同一份。每个事件都带 `run_id`，子运行用 `parent_run_id` 串成树。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    RunStarted { run_id: String, parent_run_id: Option<String>, session_id: String, profile: String },
    /// 模型输出的流式增量：文本 / 推理 / 工具调用分片（后两者为 v2 新增）。
    LlmDelta {
        run_id: String,
        step: u32,
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call: Option<ToolCallDelta>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
    },
    /// 上下文组装触发压缩（预算来自 limits.context_budget）。
    ContextCompressed { run_id: String, step: u32, trimmed_tool_results: usize, dropped_messages: usize },
    /// 计划更新（种子化或模型重规划）：三项为各状态的待办数。
    TodoUpdated { run_id: String, pending: usize, in_progress: usize, done: usize },
    /// 反思评审门一轮的结果：passed 为真表示 critic 认可（以 PASS 开头）。
    ReviewLooped { run_id: String, revision: u32, passed: bool },
    /// profile.eval 的自动评测结果（流水线/回归门消费）；answer_preview 便于失败排查。
    EvalCompleted { run_id: String, passed: bool, detail: String, answer_preview: String },
    /// 异步 delegate 已启动（handle 供 delegate_result 轮询）。
    DelegateStarted { run_id: String, handle: String, profile: String },
    /// 模型调用的 token 用量与耗时（成本/延迟追踪）。明细字段旧事件日志缺省 0。
    LlmUsage {
        run_id: String,
        step: u32,
        total_tokens: u64,
        duration_ms: u64,
        #[serde(default)]
        prompt_tokens: u64,
        #[serde(default)]
        completion_tokens: u64,
        #[serde(default)]
        cached_tokens: u64,
        #[serde(default)]
        cost_micros: u64,
    },
    LlmResponded { run_id: String, step: u32, text: String, tool_calls: usize },
    /// 工具调用开始（attempted）：args_preview 便于回放/归因；旧事件日志缺省为空。
    ToolStarted {
        run_id: String,
        name: String,
        #[serde(default)]
        call_id: String,
        #[serde(default)]
        args_preview: String,
    },
    /// 工具调用结束：call_id 关联 started，duration_ms 为执行耗时，result_preview 供排障。
    ToolFinished {
        run_id: String,
        name: String,
        #[serde(default)]
        call_id: String,
        is_error: bool,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default)]
        result_preview: String,
    },
    RunSuspended { run_id: String, reason: String },
    RunResumed { run_id: String, approved: bool },
    RunFinished { run_id: String, answer: String },
    RunFailed { run_id: String, reason: String },
}

pub type Handler = Box<dyn Fn(&Event) + Send + Sync>;

/// 前端等订阅方看到的事件来源（具体实现是引擎的事件总线）。
pub trait EventSource {
    fn subscribe(&self, handler: Handler);
}
