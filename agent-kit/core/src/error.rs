use std::fmt;

#[derive(Debug)]
pub enum AgentError {
    Manifest(String),
    Pipeline(String),
    /// 插件返回的业务错误（error.code + error.message），如 history_miss。
    Remote(String, String),
    Llm(String),
    Tool(String),
    /// Guardrail 拒绝或检查失败（fail-closed）。
    Guardrail(String),
    /// 结构化输出不符合 profile.output_schema（纠正轮后仍失败）。
    Structured(String),
    Storage(String),
    Sandbox(String),
    Stopped(String),
    Io(std::io::Error),
    Json(serde_json::Error),
}

pub type Result<T> = std::result::Result<T, AgentError>;

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentError::Manifest(m) => write!(f, "manifest error: {m}"),
            AgentError::Pipeline(m) => write!(f, "pipeline error: {m}"),
            AgentError::Remote(code, m) => write!(f, "remote error {code}: {m}"),
            AgentError::Llm(m) => write!(f, "llm error: {m}"),
            AgentError::Tool(m) => write!(f, "tool error: {m}"),
            AgentError::Guardrail(m) => write!(f, "guardrail: {m}"),
            AgentError::Structured(m) => write!(f, "structured output: {m}"),
            AgentError::Storage(m) => write!(f, "storage error: {m}"),
            AgentError::Sandbox(m) => write!(f, "sandbox error: {m}"),
            AgentError::Stopped(m) => write!(f, "stopped: {m}"),
            AgentError::Io(e) => write!(f, "io error: {e}"),
            AgentError::Json(e) => write!(f, "json error: {e}"),
        }
    }
}

impl std::error::Error for AgentError {}

impl From<std::io::Error> for AgentError {
    fn from(e: std::io::Error) -> Self {
        AgentError::Io(e)
    }
}

impl From<serde_json::Error> for AgentError {
    fn from(e: serde_json::Error) -> Self {
        AgentError::Json(e)
    }
}
