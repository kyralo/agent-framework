use serde::{Deserialize, Serialize};

/// 引擎发布的事件流：UI、日志、评测都订阅同一份。每个事件都带 `run_id`，子运行用 `parent_run_id` 串成树。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    RunStarted { run_id: String, parent_run_id: Option<String>, session_id: String, profile: String },
    /// 模型输出的流式增量。非流式实现也会发一条完整文本，前端订阅同一种事件即可。
    LlmDelta { run_id: String, step: u32, text: String },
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
    /// 模型调用的 token 用量（成本追踪）。
    LlmUsage { run_id: String, step: u32, total_tokens: u64, duration_ms: u64 },
    LlmResponded { run_id: String, step: u32, text: String, tool_calls: usize },
    ToolStarted { run_id: String, name: String },
    ToolFinished { run_id: String, name: String, is_error: bool },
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
