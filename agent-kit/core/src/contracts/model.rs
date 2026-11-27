//! 跨层共享的数据模型。字段名即线上协议字段名（snake_case JSON），Java SDK 与之一一对应。

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// 工具调用流式增量：id/name 可能只在首个分片出现，arguments_delta 是 JSON 片段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallDelta {
    pub index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments_delta: String,
}

/// 流式增量事件：文本 / 推理 / 工具调用分片。
#[derive(Debug, Clone, PartialEq)]
pub enum LlmDelta {
    Text(String),
    Reasoning(String),
    ToolCall(ToolCallDelta),
}

/// 多模态内容块。`Message.content` 始终是文本投影（日志/压缩/旧插件用），
/// `parts` 非空时由 v2 适配器优先使用；旧插件忽略 `parts` 仍能拿到文本。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    /// base64 编码的图片；`detail` 透传 provider（如 low/high/auto）。
    Image {
        mime: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// base64 编码的文档（PDF/text 等）。
    Document {
        mime: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Audio { mime: String, data: String },
    /// 推理块：`signature` 需在工具循环中原样回传（Anthropic thinking 等）。
    Reasoning {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
}

impl ContentPart {
    pub fn text_text(text: impl Into<String>) -> Self {
        ContentPart::Text { text: text.into() }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            ContentPart::Text { text } => Some(text),
            ContentPart::Reasoning { text, .. } => Some(text),
            _ => None,
        }
    }

    pub fn is_media(&self) -> bool {
        matches!(self, ContentPart::Image { .. } | ContentPart::Document { .. } | ContentPart::Audio { .. })
    }

    /// 上下文预算的字符折算：文本按实际长度；媒体按固定估算；推理含签名开销。
    pub fn weight_chars(&self) -> usize {
        match self {
            ContentPart::Text { text } => text.chars().count(),
            ContentPart::Reasoning { text, signature } => text.chars().count() + signature.as_ref().map(|s| s.len()).unwrap_or(0) + 16,
            ContentPart::Image { .. } => 4_000,
            ContentPart::Document { .. } => 8_000,
            ContentPart::Audio { .. } => 4_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// 多模态/推理内容块；空表示纯文本（`content` 即全部内容）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ContentPart>,
}

impl Message {
    fn plain(role: Role, content: impl Into<String>) -> Self {
        Message { role, content: content.into(), tool_calls: vec![], tool_call_id: None, parts: vec![] }
    }
    pub fn system(content: impl Into<String>) -> Self {
        Self::plain(Role::System, content)
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self::plain(Role::User, content)
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::plain(Role::Assistant, content)
    }
    pub fn assistant_tool_calls(calls: Vec<ToolCall>) -> Self {
        Message { role: Role::Assistant, content: String::new(), tool_calls: calls, tool_call_id: None, parts: vec![] }
    }
    pub fn assistant_tool_calls_with_parts(calls: Vec<ToolCall>, parts: Vec<ContentPart>) -> Self {
        Message { role: Role::Assistant, content: String::new(), tool_calls: calls, tool_call_id: None, parts }
    }
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Message { role: Role::Tool, content: content.into(), tool_calls: vec![], tool_call_id: Some(call_id.into()), parts: vec![] }
    }

    /// 带内容块的消息：`content` 由文本/推理块投影，保证旧插件与日志仍可读。
    pub fn with_parts(role: Role, content: impl Into<String>, parts: Vec<ContentPart>) -> Self {
        Message { role, content: content.into(), tool_calls: vec![], tool_call_id: None, parts }
    }

    pub fn tool_result_parts(call_id: impl Into<String>, content: impl Into<String>, parts: Vec<ContentPart>) -> Self {
        Message { role: Role::Tool, content: content.into(), tool_calls: vec![], tool_call_id: Some(call_id.into()), parts }
    }

    /// 文本投影：parts 非空时拼接 text/reasoning；否则返回 content。
    pub fn text_projection(&self) -> String {
        if self.parts.is_empty() {
            self.content.clone()
        } else {
            self.parts.iter().filter_map(|p| p.as_text()).collect::<Vec<_>>().join("\n")
        }
    }
}

/// 工具的副作用等级，权限策略据此决定放行、询问还是拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SideEffect {
    #[default]
    Read,
    Write,
    Dangerous,
}

fn default_timeout_ms() -> u64 {
    5000
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// JSON Schema，描述参数。
    #[serde(default)]
    pub parameters: Value,
    #[serde(default)]
    pub side_effect: SideEffect,
    /// 引擎强制执行：远程工具超过它就断开等待并向模型返回错误结果。
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

/// 大结果的引用：内容已溢盘（BlobStore），历史里只留摘要，模型按需读取。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResultRef {
    /// 引用 id（文件名，进程内唯一）。
    pub id: String,
    /// 原始字节数。
    pub size: usize,
    /// 简单校验值（FNV-64a，十六进制），用于完整性核对。
    pub checksum: String,
    /// 内容类型，当前恒为 "text"。
    #[serde(default = "default_ref_kind")]
    pub kind: String,
}

fn default_ref_kind() -> String {
    "text".to_string()
}

fn fnv64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in data {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

impl ResultRef {
    pub fn of(content: &str) -> Self {
        let bytes = content.as_bytes();
        ResultRef {
            id: format!("b-{:016x}", fnv64(bytes)),
            size: bytes.len(),
            checksum: format!("{:016x}", fnv64(bytes)),
            kind: default_ref_kind(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
    /// 超过阈值时引擎把内容溢盘，这里只留引用（历史里是摘要文本）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<ResultRef>,
    /// 多模态工具结果（如截图/文档）；空表示纯文本。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ContentPart>,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        ToolResult { content: content.into(), is_error: false, reference: None, parts: vec![] }
    }
    /// 错误以模型可读的文本回传，让模型有机会自我修正。
    pub fn error(content: impl Into<String>) -> Self {
        ToolResult { content: content.into(), is_error: true, reference: None, parts: vec![] }
    }
    pub fn ok_with_parts(content: impl Into<String>, parts: Vec<ContentPart>) -> Self {
        ToolResult { content: content.into(), is_error: false, reference: None, parts }
    }
}

/// 单次模型调用的采样参数。字段为 None/空时由 adapter 使用 provider 默认值。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelParams {
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub stop: Vec<String>,
    /// "auto" / "none" / "required" 或具体工具名（provider 支持时映射）。
    #[serde(default)]
    pub tool_choice: Option<String>,
    /// 推理模型强度提示（OpenAI reasoning_effort 等）。
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub parallel_tool_calls: Option<bool>,
}

/// 结构化输出要求：引擎在模型返回后按 `schema` 校验，失败可触发一次纠正轮。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseFormat {
    pub name: String,
    pub schema: Value,
    #[serde(default)]
    pub strict: bool,
}

/// provider 上报的 token 用量明细（total_tokens 为 0 时引擎回退到 LlmResponse.total_tokens）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmRequest {
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    /// Agent 状态栏（§2.6）：步数/预算/工具计数/时间的元信息块。
    /// 独立于对话历史——每步变化不破坏增量传输的前缀匹配与 KV Cache。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_bar: Option<String>,
    /// 本次调用的采样参数（profile.model_params）；None 用 provider 默认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<ModelParams>,
    /// 结构化输出 schema；引擎在最终答案上校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmResponse {
    pub message: Message,
    /// 本次调用的 token 用量（provider 填写；0 表示未报告）。
    #[serde(default)]
    pub total_tokens: u64,
    /// 明细用量；存在时引擎优先使用它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// provider 的结束原因（stop/length/tool_calls/...）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    /// adapter 已解析的结构化输出（可选；引擎也会从 content 解析）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
}

impl LlmResponse {
    pub fn new(message: Message) -> Self {
        LlmResponse { message, total_tokens: 0, usage: None, finish_reason: None, structured: None }
    }

    /// 便捷构造：只上报总量（无明细 usage）。
    pub fn with_tokens(message: Message, total_tokens: u64) -> Self {
        LlmResponse { message, total_tokens, usage: None, finish_reason: None, structured: None }
    }
}

/// 贯穿每次调用的上下文，经消息管线透传给扩展。
#[derive(Debug, Clone)]
pub struct CallCtx {
    pub session_id: String,
    pub run_id: String,
    /// 工具调用时才有；与 `run_id` 组合成幂等键。
    pub call_id: String,
    pub trace_id: String,
    /// 主体的角色（RBAC）：profile 指派 ∪ 运行请求声明，沿 delegate 运行树传播。
    pub roles: Vec<String>,
}

impl CallCtx {
    pub fn idempotency_key(&self) -> String {
        format!("{}:{}", self.run_id, self.call_id)
    }
}

// ----------------------------- 规划（待办板，由引擎持有） -----------------------------

/// 待办项的状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Done,
}

/// 一条待办：模型经内置 `todo_write` 工具维护（自我规划/重规划），
/// 或由 Planner 槽位的任务分解结果种子化（plan-then-execute）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TodoItem {
    pub text: String,
    #[serde(default)]
    pub status: TodoStatus,
}

// ----------------------------- 运行状态（由引擎持有） -----------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Running,
    Suspended,
    Finished,
    Failed,
}

/// 内循环状态机的游标。每次迁移都会存一次检查点。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Cursor {
    AwaitModel,
    /// 正在逐个执行 `pending_calls`，`next` 是下一个要执行的下标。
    RunTools { next: usize },
    Done,
}

/// 挂起信息：等人工审批。`nonce` 与 `run_id` 组成恢复令牌。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suspension {
    pub reason: String,
    pub call_id: String,
    pub tool: String,
    pub nonce: String,
}

/// 检查点格式版本（写入 `RunState.state_version`）。
/// 读取时高于本引擎支持的版本即拒绝加载（见 `StateManager::load`）——
/// 未来格式破坏性变更时升版本号，旧引擎给出明确错误而不是静默解析错乱。
pub const RUN_STATE_VERSION: u32 = 1;

fn default_run_state_version() -> u32 {
    RUN_STATE_VERSION
}

/// 一次运行的完整状态，同时也是检查点的内容。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunState {
    pub run_id: String,
    pub parent_run_id: Option<String>,
    pub session_id: String,
    pub profile: String,
    pub depth: u32,
    pub input: String,
    pub messages: Vec<Message>,
    pub notes: Vec<String>,
    pub steps: u32,
    pub cursor: Cursor,
    pub status: RunStatus,
    pub pending_calls: Vec<ToolCall>,
    pub answer: Option<String>,
    pub suspended: Option<Suspension>,
    /// 已获批准、可跳过权限询问的那次调用。
    pub approved_call: Option<String>,
    /// 主体的角色（RBAC），随检查点保存；恢复后保持不变。
    #[serde(default)]
    pub roles: Vec<String>,
    /// 当前计划（待办板快照），随检查点保存；恢复后还原到引擎的待办板。
    #[serde(default)]
    pub todos: Vec<TodoItem>,
    /// 评审门已消耗的修订次数，随检查点保存。
    #[serde(default)]
    pub revisions: u32,
    /// 结构化输出校验失败后的纠正轮次数（硬顶 1），随检查点保存。
    #[serde(default)]
    pub output_retries: u32,
    /// 本 run 已消耗的 token / 成本（微美元）；恢复时据此重建剩余预算。
    #[serde(default)]
    pub used_tokens: u64,
    #[serde(default)]
    pub used_cost_micros: u64,
    /// 运行开始的 Unix 毫秒时间戳，随检查点保存：恢复后据此计算 `run_timeout_ms`
    /// 的剩余时限，而不是把整个时限重新送给一次恢复的运行。旧检查点缺省 0（视为不限时）。
    #[serde(default)]
    pub started_at_ms: u64,
    /// 本次运行是否参与会话历史：true 时启动加载 `SessionSnapshot`、成功结束写回。
    /// 旧检查点缺省 false（保持"每个 run 独立"的旧行为）。
    #[serde(default)]
    pub continue_session: bool,
    /// 检查点格式版本。旧检查点（无此字段）按当前版本对待——迄今为止的格式变更
    /// 都是"新增带缺省值的字段"，向后兼容；高于引擎支持版本的检查点拒绝加载。
    #[serde(default = "default_run_state_version")]
    pub state_version: u32,
    pub failure: Option<String>,
}

impl RunState {
    pub fn resume_token(&self) -> Option<String> {
        self.suspended.as_ref().map(|s| format!("{}:{}", self.run_id, s.nonce))
    }
}

/// 会话快照：跨 run 的完整消息历史。引擎只负责读写与拼装，不解释业务含义。
///
/// v1 每次成功 run 整体覆盖保存（简单、后端无关）；消息级增量留到后续版本，
/// 与 `RunState` 的检查点增量策略解耦。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    #[serde(default)]
    pub messages: Vec<Message>,
    /// 快照版本（每次保存 +1），供后续乐观并发/分叉使用。
    #[serde(default)]
    pub version: u64,
    /// 最后写入的 Unix 毫秒时间戳。
    #[serde(default)]
    pub updated_at_ms: u64,
}
