//! 混合记忆存储：四种格式的统一入口 + SQLite 持久化。

use std::collections::BTreeMap;
use std::path::PathBuf;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use super::record::{format_str, parse_format, MemoryFormat, MemoryRecord};
use crate::error::{AgentError, Result};

/// 生成记忆 id。
pub fn new_mem_id() -> String {
    crate::engine::state::new_id("mem")
}

/// 混合记忆存储：四种格式的统一入口 + SQLite 持久化。
///
/// 写入时按 format 路由到对应的子索引；检索时跨格式统一搜索。
/// "关键少量 → AdvancedCard, 大量非关键 → SimpleNote, 其余 → 混合" 的策略由调用方（模型）决定。
pub struct HybridMemoryStore {
    conn: std::sync::Mutex<Connection>,
    /// Simple Notes 索引：key → record_id（O(1) 读写）。
    simple_index: std::sync::Mutex<BTreeMap<String, String>>,
}

fn mem_poisoned() -> AgentError {
    AgentError::Storage("memory store poisoned".to_string())
}

/// 跨连接写锁争用重试(与 defaults/sqlite_store 同语义):busy_timeout 对个别
/// WAL 锁升级场景不生效,显式退避重试。
fn on_locked<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut wait = std::time::Duration::from_millis(20);
    for attempt in 0..10 {
        match f() {
            Err(crate::error::AgentError::Storage(m)) if m.contains("locked") && attempt < 9 => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(std::time::Duration::from_millis(500));
            }
            other => return other,
        }
    }
    unreachable!("retry loop always returns within 10 attempts")
}

impl HybridMemoryStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| AgentError::Storage(format!("cannot create {}: {e}", parent.display())))?;
        }
        let conn = Connection::open(&path)
            .map_err(|e| AgentError::Storage(format!("cannot open {}: {e}", path.display())))?;
        conn.execute_batch(r#"
            PRAGMA busy_timeout = 5000;
            PRAGMA journal_mode = WAL;
            CREATE TABLE IF NOT EXISTS memories (
                id         TEXT PRIMARY KEY,
                format     TEXT NOT NULL,
                content    TEXT NOT NULL,
                backstory  TEXT,
                person     TEXT,
                relationship TEXT,
                tags       TEXT DEFAULT '[]',
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                confidence REAL DEFAULT 1.0
            );
            CREATE INDEX IF NOT EXISTS idx_mem_format ON memories(format);
            CREATE INDEX IF NOT EXISTS idx_mem_tags ON memories(tags);
        
"#)
        .map_err(|e| AgentError::Storage(e.to_string()))?;

        let store = HybridMemoryStore {
            conn: std::sync::Mutex::new(conn),
            simple_index: std::sync::Mutex::new(BTreeMap::new()),
        };
        store.rebuild_simple_index()?;
        Ok(store)
    }

    pub fn from_env() -> Result<Self> {
        let dir = std::env::var("AGENT_KIT_STATE_DIR").unwrap_or_else(|_| ".agent-kit-state".to_string());
        Self::new(PathBuf::from(dir).join("memory.db"))
    }

    fn rebuild_simple_index(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| mem_poisoned())?;
        let mut stmt = conn
            .prepare("SELECT id, content FROM memories WHERE format = 'simple_note'")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut index = self.simple_index.lock().map_err(|_| mem_poisoned())?;
        index.clear();
        for row in rows {
            let (id, content_json) = row.map_err(|e| AgentError::Storage(e.to_string()))?;
            if let Ok(content) = serde_json::from_str::<Value>(&content_json) {
                if let Some(key) = content.get("key").and_then(Value::as_str) {
                    index.insert(key.to_string(), id);
                }
            }
        }
        Ok(())
    }

    // ---------------- 写入 ----------------

    pub fn store(&self, record: &MemoryRecord) -> Result<()> {
        on_locked(|| {        let conn = self.conn.lock().map_err(|_| mem_poisoned())?;
            let content = serde_json::to_string(&record.content)?;
            let backstory = record.backstory.as_deref();
            let person = record.person.as_ref().map(|p| serde_json::to_string(p).unwrap_or_default());
            let relationship = record.relationship.as_deref();
            let tags = serde_json::to_string(&record.tags)?;
    
            conn.execute(
                "INSERT INTO memories (id, format, content, backstory, person, relationship, tags, created_at, updated_at, confidence)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(id) DO UPDATE SET content = excluded.content,
                   backstory = excluded.backstory, person = excluded.person,
                   relationship = excluded.relationship, tags = excluded.tags,
                   updated_at = excluded.updated_at, confidence = excluded.confidence",
                params![
                    record.id, format_str(record.format), content,
                    backstory, person, relationship, tags,
                    i64::try_from(record.created_at).unwrap_or(i64::MAX),
                    i64::try_from(record.updated_at).unwrap_or(i64::MAX),
                    record.confidence,
                ],
            )
            .map_err(|e| AgentError::Storage(e.to_string()))?;
    
            // Simple Note 更新索引
            if record.format == MemoryFormat::SimpleNote {
                if let Some(key) = record.content.get("key").and_then(Value::as_str) {
                    self.simple_index
                        .lock()
                        .map_err(|_| mem_poisoned())?
                        .insert(key.to_string(), record.id.clone());
                }
            }
            Ok(())
        })
    }

    // ---------------- 检索 ----------------

    /// 按查询文本检索（跨格式，子串匹配 + 按置信度排序）。
    pub fn recall(&self, query: &str, top_k: usize) -> Result<Vec<MemoryRecord>> {
        if query.trim().is_empty() {
            return Ok(vec![]);
        }
        let conn = self.conn.lock().map_err(|_| mem_poisoned())?;
        let mut stmt = conn
            .prepare("SELECT id, format, content, backstory, person, relationship, tags, created_at, updated_at, confidence FROM memories ORDER BY confidence DESC, updated_at DESC")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?, row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?.max(0) as u64,
                    row.get::<_, i64>(8)?.max(0) as u64,
                    row.get::<_, f64>(9)?,
                ))
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        // 分词匹配：查询拆成词,任一词在 search_text 中命中即算匹配
        let q_words: Vec<String> = query
            .to_lowercase()
            .split(|c: char| c.is_whitespace() || c == '，' || c == '。')
            .filter(|w| !w.is_empty())
            .map(String::from)
            .collect();
        let mut scored: Vec<(f64, MemoryRecord)> = vec![];
        for row in rows {
            let (id, fmt, content, backstory, person, relationship, tags, created, updated, conf) =
                row.map_err(|e| AgentError::Storage(e.to_string()))?;
            let record = MemoryRecord {
                id,
                format: parse_format(&fmt),
                content: serde_json::from_str(&content)?,
                backstory,
                person: person.and_then(|p| serde_json::from_str(&p).ok()),
                relationship,
                tags: serde_json::from_str(&tags).unwrap_or_default(),
                created_at: created,
                updated_at: updated,
                confidence: conf,
            };
            let text = record.search_text().to_lowercase();
            if q_words.iter().any(|w| text.contains(w.as_str())) {
                scored.push((conf, record));
            }
        }
        scored.truncate(top_k);
        Ok(scored.into_iter().map(|(_, r)| r).collect())
    }

    /// O(1) 精确查找（仅 Simple Notes）。
    pub fn get_simple(&self, key: &str) -> Result<Option<String>> {
        let index = self.simple_index.lock().map_err(|_| mem_poisoned())?;
        if let Some(id) = index.get(key) {
            let conn = self.conn.lock().map_err(|_| mem_poisoned())?;
            let content: Option<String> = conn
                .query_row("SELECT content FROM memories WHERE id = ?", params![id], |r| r.get(0))
                .optional()
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            if let Some(json) = content {
                if let Ok(v) = serde_json::from_str::<Value>(&json) {
                    return Ok(v.get("value").and_then(Value::as_str).map(String::from));
                }
            }
        }
        Ok(None)
    }

    /// 按实体检索（仅 Advanced Cards）：找关于某人的所有记忆。
    pub fn recall_by_person(&self, person_name: &str) -> Result<Vec<MemoryRecord>> {
        Ok(self
            .recall(person_name, 20)?
            .into_iter()
            .filter(|r| r.person.is_some())
            .filter(|r| {
                let p = r.person.as_ref().unwrap();
                p.name.contains(person_name) || p.role.contains(person_name)
            })
            .collect())
    }

    /// 按关系检索（仅 Advanced Cards）：找所有"用户父亲的医生"等。
    pub fn recall_by_relationship(&self, relationship: &str) -> Result<Vec<MemoryRecord>> {
        Ok(self.recall(relationship, 20)?
            .into_iter()
            .filter(|r| r.relationship.as_ref().map(|r| r.contains(relationship)).unwrap_or(false))
            .collect())
    }

    /// 按标签/类别批量检索。
    pub fn recall_by_tag(&self, tag: &str) -> Result<Vec<MemoryRecord>> {
        let all = self.recall(tag, 100)?;
        Ok(all.into_iter().filter(|r| r.tags.iter().any(|t| t == tag)).collect())
    }

    // ---------------- 更新 ----------------

    /// JSON Card 路径更新：修改 "work.position.title" 不影响 "work.company.name"。
    pub fn update_json_card(&self, id: &str, path: &str, value: Value) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| mem_poisoned())?;
        let content: Option<String> = conn
            .query_row("SELECT content FROM memories WHERE id = ?", params![id], |r| r.get(0))
            .optional()
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let Some(json) = content else {
            return Err(AgentError::Storage(format!("memory {id} not found")));
        };
        let mut card: Value = serde_json::from_str(&json)?;
        let parts: Vec<&str> = path.split('.').collect();
        card = set_nested(card, &parts, value);
        let updated = serde_json::to_string(&card)?;
        conn.execute(
            "UPDATE memories SET content = ?, updated_at = ? WHERE id = ?",
            params![updated, i64::try_from(MemoryRecord::now_ms()).unwrap_or(i64::MAX), id],
        )
        .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    // ---------------- 遗忘 ----------------

    pub fn forget(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| mem_poisoned())?;
        conn.execute("DELETE FROM memories WHERE id = ?", params![id])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(())
    }

    pub fn forget_tag(&self, tag: &str) -> Result<usize> {
        let conn = self.conn.lock().map_err(|_| mem_poisoned())?;
        let n = conn
            .execute("DELETE FROM memories WHERE tags LIKE ?", params![format!("%\"{tag}\"%")])
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(n)
    }

    pub fn count(&self) -> Result<usize> {
        let conn = self.conn.lock().map_err(|_| mem_poisoned())?;
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        Ok(n as usize)
    }
}

/// 递归设置嵌套 JSON 路径的值。
fn set_nested(mut root: Value, path: &[&str], value: Value) -> Value {
    if path.is_empty() {
        return value;
    }
    let key = path[0];
    if path.len() == 1 {
        root[key] = value;
        return root;
    }
    if root[key].is_null() {
        root[key] = serde_json::json!({});
    }
    let child = root[key].clone();
    root[key] = set_nested(child, &path[1..], value);
    root
}


// ================================================================ 内置工具

