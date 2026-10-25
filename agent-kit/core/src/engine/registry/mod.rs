//! registry：清单解析与校验、槽位表、按清单装配与降级。

pub mod assemble;
pub mod manifest;
pub mod slots;

pub use assemble::Runtime;
