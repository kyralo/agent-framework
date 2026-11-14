//! Agent 骨架：Rust 基座。
//!
//! ```text
//! contracts/  各槽位的 trait + 线上数据模型     （协议的类型来源）
//! engine/     transport · supervisor · registry · guard · run_loop · state   （只含机制）
//! defaults/   最简内置实例                       （仅用于测试与降级）
//! ```
//!
//! 依赖方向单向：`contracts` ← `engine`；`defaults` 只依赖 `contracts`。

pub mod backup;
pub mod contracts;
pub mod defaults;
pub mod engine;
pub mod error;

// 常用路径的别名，便于测试与调用方。
pub use engine::registry::{manifest, slots};
pub use engine::transport as pipeline;

pub mod runtime {
    pub use crate::engine::registry::assemble::Runtime;
}
