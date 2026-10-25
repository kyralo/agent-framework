//! 记忆数据结构：四种格式与统一记录。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::store::new_mem_id;

/// 主体身份（Advanced Card）：这条记忆是"为谁"存的。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Person {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub role: String,
}

/// 记忆格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryFormat {
    SimpleNote, EnhancedNote, JsonCard, AdvancedCard,
}

fn default_confidence() -> f64 { 1.0 }

/// 一条用户记忆。Simple/Enhanced 只用 content；JsonCard 用嵌套 data；
/// AdvancedCard 用全部元字段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: String,
    pub format: MemoryFormat,
    pub content: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backstory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<Person>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relationship: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default = "default_confidence")]
    pub confidence: f64,
}

impl MemoryRecord {
    pub(crate) fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn simple(key: &str, value: &str) -> Self {
        MemoryRecord {
            id: new_mem_id(),
            format: MemoryFormat::SimpleNote,
            content: serde_json::json!({"key": key, "value": value}),
            backstory: None, person: None, relationship: None,
            tags: vec![], created_at: Self::now_ms(), updated_at: Self::now_ms(),
            confidence: 1.0,
        }
    }

    pub fn enhanced(text: &str, tags: Vec<String>) -> Self {
        MemoryRecord {
            id: new_mem_id(),
            format: MemoryFormat::EnhancedNote,
            content: serde_json::json!({"text": text}),
            backstory: None, person: None, relationship: None,
            tags, created_at: Self::now_ms(), updated_at: Self::now_ms(),
            confidence: 1.0,
        }
    }

    pub fn json_card(path: &str, value: Value) -> Self {
        let parts: Vec<&str> = path.split('.').collect();
        let category = parts.first().copied().unwrap_or("general").to_string();
        let card = set_nested(serde_json::json!({}), &parts, value);
        MemoryRecord {
            id: new_mem_id(),
            format: MemoryFormat::JsonCard,
            content: card,
            backstory: None, person: None, relationship: None,
            tags: vec![category], created_at: Self::now_ms(), updated_at: Self::now_ms(),
            confidence: 1.0,
        }
    }

    pub fn advanced(category: &str, data: Value, backstory: &str, person: Person, relationship: &str) -> Self {
        MemoryRecord {
            id: new_mem_id(),
            format: MemoryFormat::AdvancedCard,
            content: data,
            backstory: Some(backstory.to_string()),
            person: Some(person),
            relationship: Some(relationship.to_string()),
            tags: vec![category.to_string()],
            created_at: Self::now_ms(), updated_at: Self::now_ms(),
            confidence: 1.0,
        }
    }

    /// 检索用的全文。
    pub fn search_text(&self) -> String {
        let mut parts = vec![serde_json::to_string(&self.content).unwrap_or_default()];
        if let Some(b) = &self.backstory { parts.push(b.clone()); }
        if let Some(p) = &self.person { parts.push(p.name.clone()); parts.push(p.role.clone()); }
        if let Some(r) = &self.relationship { parts.push(r.clone()); }
        parts.extend(self.tags.iter().cloned());
        parts.join(" ")
    }
}

/// 递归设置嵌套 JSON 路径。
pub fn set_nested(mut root: Value, path: &[&str], value: Value) -> Value {
    if path.is_empty() { return value; }
    let key = path[0];
    if path.len() == 1 {
        root[key] = value;
        return root;
    }
    if root[key].is_null() { root[key] = serde_json::json!({}); }
    let child = root[key].clone();
    root[key] = set_nested(child, &path[1..], value);
    root
}

pub fn format_str(f: MemoryFormat) -> &'static str {
    match f {
        MemoryFormat::SimpleNote => "simple_note",
        MemoryFormat::EnhancedNote => "enhanced_note",
        MemoryFormat::JsonCard => "json_card",
        MemoryFormat::AdvancedCard => "advanced_card",
    }
}

pub fn parse_format(s: &str) -> MemoryFormat {
    match s {
        "simple_note" => MemoryFormat::SimpleNote,
        "enhanced_note" => MemoryFormat::EnhancedNote,
        "json_card" => MemoryFormat::JsonCard,
        "advanced_card" => MemoryFormat::AdvancedCard,
        _ => MemoryFormat::SimpleNote,
    }
}
