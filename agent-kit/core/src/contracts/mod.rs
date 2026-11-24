//! 契约层：每个槽位的 trait 与线上数据模型。
//!
//! 它是协议的类型来源：引擎依赖它，内置实例（`defaults`）依赖它，Java SDK 的接口与之一一对应。
//! 这里不放任何实现，也不依赖引擎。

pub mod context;
pub mod evals;
pub mod events;
pub mod frontend;
pub mod guardrail;
pub mod hooks;
pub mod llm;
pub mod memory;
pub mod model;
pub mod permission;
pub mod planner;
pub mod sandbox;
pub mod state_store;
pub mod tool;
pub mod tracer;

pub use context::{Assembled, ContextAssembler, Summarizer, TaskAwareAssembler};
pub use evals::{EvalReport, Evaluator};
pub use events::{Event, EventSource};
pub use frontend::{Approval, ApprovalRequest, Frontend};
pub use guardrail::{Guardrail, GuardrailStage, GuardrailVerdict};
pub use hooks::{Hook, MemorySource};
pub use llm::LlmProvider;
pub use memory::MemoryStore;
pub use model::*;
pub use permission::{Decision, PermissionPolicy, RoleDef, RoleTable};
pub use planner::Planner;
pub use sandbox::{ExecOutput, Sandbox};
pub use state_store::StateStore;
pub use tool::Tool;
pub use tracer::Tracer;
