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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    fn plain(role: Role, content: impl Into<String>) -> Self {
        Message { role, content: content.into(), tool_calls: vec![], tool_call_id: None }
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
        Message { role: Role::Assistant, content: String::new(), tool_calls: calls, tool_call_id: None }
    }
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Message { role: Role::Tool, content: content.into(), tool_calls: vec![], tool_call_id: Some(call_id.into()) }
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
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        ToolResult { content: content.into(), is_error: false, reference: None }
    }
    /// 错误以模型可读的文本回传，让模型有机会自我修正。
    pub fn error(content: impl Into<String>) -> Self {
        ToolResult { content: content.into(), is_error: true, reference: None }
    }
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmResponse {
    pub message: Message,
    /// 本次调用的 token 用量（provider 填写；0 表示未报告）。
    #[serde(default)]
    pub total_tokens: u64,
}

impl LlmResponse {
    pub fn new(message: Message) -> Self {
        LlmResponse { message, total_tokens: 0 }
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
    /// 运行开始的 Unix 毫秒时间戳，随检查点保存：恢复后据此计算 `run_timeout_ms`
    /// 的剩余时限，而不是把整个时限重新送给一次恢复的运行。旧检查点缺省 0（视为不限时）。
    #[serde(default)]
    pub started_at_ms: u64,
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
