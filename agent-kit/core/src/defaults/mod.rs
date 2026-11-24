//! 内置实例：每个槽位至少一个实现，按实际功能开发，用作测试基线与扩展不可用时的降级。
//! 只依赖 `contracts`，不依赖引擎。装配时按 manifest 的 `builtin` 字段选择（见 slots.rs 的 builtins 列表）。

mod context;
mod evals;
mod frontend;
mod guardrails;
mod hooks;
mod llm;
mod memory;
mod otlp;
mod permission;
mod planner;
mod sandbox;
mod sqlite_store;
mod state_store;
mod tools;
mod tracer;

pub use context::{BudgetAssembler, EchoSummarizer, LayeredAssembler, LlmSummarizer, SimpleAssembler};
pub use evals::ContainsEvaluator;
pub use frontend::{CliFrontend, PromptFrontend};
pub use guardrails::RulesGuardrail;
pub use hooks::LoggingHook;
pub use llm::EchoLlm;
pub use memory::InMemoryStore;
pub use otlp::OtlpTracer;
pub use permission::{RbacPolicy, ReadOnlyPolicy};
pub use planner::NoopPlanner;
pub use sandbox::{DenySandbox, LocalSandbox};
pub use state_store::{FileStateStore, InMemoryStateStore};
pub use sqlite_store::SqliteStateStore;
pub use tools::ClockTool;
pub use tracer::StderrTracer;
