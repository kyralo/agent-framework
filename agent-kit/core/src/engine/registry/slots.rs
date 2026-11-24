//! 槽位表：骨架每个功能模块是一个"槽位"，这里是它们的静态定义。
//! manifest 的校验、运行时装配都以这张表为准。

use super::manifest::Mode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cardinality {
    /// 同一时刻只能有一个实现（模型层、上下文组装……）。
    Single,
    /// 允许多个实现并存（工具、hooks）。
    Multi,
}

#[derive(Debug)]
pub struct SlotDef {
    pub layer: &'static str,
    pub name: &'static str,
    pub cardinality: Cardinality,
    /// 允许的扩展模式。
    pub modes: &'static [Mode],
    /// 内置实现名，第一个是默认值。
    pub builtins: &'static [&'static str],
    /// 可在 manifest 中关闭。
    pub optional: bool,
    /// 消息管线是否已接通该槽位。未接通的槽位只有 trait 和内置实现。
    pub wired: bool,
}

/// 可被扩展替换或增补的槽位按三层组织。引擎自身（transport、supervisor、registry、guard、loop、state）不是槽位。
pub const LAYERS: &[&str] = &["capability", "policy", "foundation"];

const REPLACE: &[Mode] = &[Mode::Replace];
const ADD: &[Mode] = &[Mode::Add];
const INTERCEPT: &[Mode] = &[Mode::Intercept];

pub static SLOTS: &[SlotDef] = &[
    // 能力：模型、工具、上下文、记忆、规划
    SlotDef { layer: "capability", name: "llm", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["echo"], optional: false, wired: true },
    SlotDef { layer: "capability", name: "tools", cardinality: Cardinality::Multi, modes: ADD, builtins: &["clock", "mcp", "read_reference", "todo_write", "file_read", "file_edit", "file_write", "team_note_write", "team_note_read", "tool_detail", "retrieval_add", "retrieval_search", "memory_write", "memory_read", "skill_load", "git_status", "git_diff", "git_commit", "code_search"], optional: false, wired: true },
    SlotDef { layer: "capability", name: "context", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["budget", "simple", "layered"], optional: false, wired: true },
    SlotDef { layer: "capability", name: "memory", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["in_memory"], optional: true, wired: true },
    SlotDef { layer: "capability", name: "planner", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["noop"], optional: true, wired: true },
    // 策略：权限规则、hooks、追踪、评测
    SlotDef { layer: "policy", name: "permission", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["read_only", "rbac"], optional: false, wired: true },
    SlotDef { layer: "policy", name: "hooks", cardinality: Cardinality::Multi, modes: INTERCEPT, builtins: &["logging"], optional: true, wired: true },
    SlotDef { layer: "policy", name: "guardrails", cardinality: Cardinality::Multi, modes: ADD, builtins: &["rules"], optional: true, wired: true },
    SlotDef { layer: "policy", name: "tracer", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["stderr", "otlp"], optional: true, wired: true },
    SlotDef { layer: "policy", name: "evals", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["contains"], optional: true, wired: true },
    // 基础设施后端：状态存储、沙箱
    SlotDef { layer: "foundation", name: "state_store", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["in_memory", "file", "sqlite"], optional: false, wired: true },
    SlotDef { layer: "foundation", name: "sandbox", cardinality: Cardinality::Single, modes: REPLACE, builtins: &["deny", "local"], optional: true, wired: true },
];

pub fn find(name: &str) -> Option<&'static SlotDef> {
    SLOTS.iter().find(|s| s.name == name)
}
