use std::sync::Mutex;

use crate::contracts::MemoryStore;
use crate::error::{AgentError, Result};

/// 最多保留的条目数：超过即遗忘最旧的（先入先出），记忆不会无限增长。
pub const MAX_ENTRIES: usize = 128;
/// 单次召回最多返回的条数，召回结果本身也要占上下文预算。
pub const MAX_RECALLED: usize = 8;

/// 进程内记忆：同 key 覆盖（更新策略），超上限遗忘最旧的（遗忘策略），
/// 按子串匹配召回；查询为空时返回最近的几条作为兜底背景。
#[derive(Default)]
pub struct InMemoryStore {
    entries: Mutex<Vec<(String, String)>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MemoryStore for InMemoryStore {
    fn remember(&self, key: &str, value: &str) -> Result<()> {
        let mut entries = self.entries.lock().map_err(|_| AgentError::Storage("memory poisoned".into()))?;
        entries.retain(|(k, _)| k != key);
        entries.push((key.to_string(), value.to_string()));
        let excess = entries.len().saturating_sub(MAX_ENTRIES);
        entries.drain(0..excess);
        Ok(())
    }

    fn recall(&self, query: &str) -> Result<Vec<String>> {
        let entries = self.entries.lock().map_err(|_| AgentError::Storage("memory poisoned".into()))?;
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Ok(entries.iter().rev().take(MAX_RECALLED).map(|(_, v)| v.clone()).collect());
        }
        Ok(entries
            .iter()
            .filter(|(_, v)| v.to_lowercase().contains(&q))
            .rev()
            .take(MAX_RECALLED)
            .map(|(_, v)| v.clone())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remember_overwrites_same_key_and_recall_matches() {
        let m = InMemoryStore::new();
        m.remember("k", "likes tea").unwrap();
        m.remember("k", "likes coffee").unwrap();
        assert_eq!(m.recall("coffee").unwrap(), vec!["likes coffee".to_string()]);
        assert!(m.recall("tea").unwrap().is_empty(), "同 key 覆盖后旧值不应再被召回");
    }

    #[test]
    fn forgets_the_oldest_beyond_the_cap() {
        let m = InMemoryStore::new();
        for i in 0..(MAX_ENTRIES + 10) {
            m.remember(&format!("k{i}"), &format!("note {i}")).unwrap();
        }
        assert!(m.recall("note 0").unwrap().is_empty(), "最旧的已被遗忘");
        assert!(!m.recall(&format!("note {}", MAX_ENTRIES + 9)).unwrap().is_empty());
    }

    #[test]
    fn recall_returns_recent_notes_for_an_empty_query() {
        let m = InMemoryStore::new();
        m.remember("a", "alpha note").unwrap();
        m.remember("b", "beta note").unwrap();
        assert_eq!(m.recall("").unwrap(), vec!["beta note".to_string(), "alpha note".to_string()], "空查询返回最近几条（新的在前）");
    }

    #[test]
    fn recall_is_capped() {
        let m = InMemoryStore::new();
        for i in 0..20 {
            m.remember(&format!("k{i}"), &format!("shared note {i}")).unwrap();
        }
        assert_eq!(m.recall("shared").unwrap().len(), MAX_RECALLED);
    }
}
