use crate::error::Result;

/// 长期记忆存取。
pub trait MemoryStore: Send + Sync {
    fn remember(&self, key: &str, value: &str) -> Result<()>;
    fn recall(&self, query: &str) -> Result<Vec<String>>;
}
