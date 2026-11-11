//! 用户记忆系统：四种存储格式 + 混合路由（§3.1.3）。

pub mod record;
pub mod store;
pub mod tools;

pub use record::{MemoryFormat, MemoryRecord, Person};
pub use store::HybridMemoryStore;
pub use tools::{MemoryReadTool, MemoryWriteTool, SlotMemoryReadTool, SlotMemoryWriteTool};

#[cfg(test)]
mod tests;
