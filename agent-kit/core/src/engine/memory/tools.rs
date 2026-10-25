//! 记忆内置工具：memory_write / memory_read。

use serde_json::Value;

use super::record::{format_str, MemoryFormat, MemoryRecord, Person};
use super::store::HybridMemoryStore;
use crate::contracts::{CallCtx, Tool, ToolResult};
use crate::error::Result;

pub struct MemoryWriteTool {
    store: std::sync::Arc<HybridMemoryStore>,
    /// 写入前策略回调(hook on_memory_write,source=Model);None 时不过策略。
    pub on_write: Option<std::sync::Arc<dyn Fn(&str, &str) -> bool + Send + Sync>>,
}

impl MemoryWriteTool {
    pub fn new(store: std::sync::Arc<HybridMemoryStore>) -> Self {
        MemoryWriteTool { store, on_write: None }
    }
}

impl crate::contracts::Tool for MemoryWriteTool {
    fn spec(&self) -> crate::contracts::ToolSpec {
        serde_json::from_value(serde_json::json!({
            "name": "memory_write",
            "description": "Store a memory about the user. Choose format: simple_note (atomic fact), enhanced_note (full paragraph), json_card (structured path like work.position.title), advanced_card (with person/relationship/backstory for disambiguation).",
            "parameters": {
                "type": "object",
                "properties": {
                    "format": {"type": "string", "enum": ["simple_note", "enhanced_note", "json_card", "advanced_card"]},
                    "key": {"type": "string", "description": "simple_note: the fact key (e.g. 'email')"},
                    "value": {"type": "string", "description": "simple_note: the fact value"},
                    "text": {"type": "string", "description": "enhanced_note: full paragraph"},
                    "path": {"type": "string", "description": "json_card: dot-separated path (e.g. 'work.position.title')"},
                    "data": {"type": "object", "description": "json_card/advanced_card: structured data"},
                    "backstory": {"type": "string", "description": "advanced_card: why this was stored"},
                    "person_name": {"type": "string", "description": "advanced_card: who this is about"},
                    "person_role": {"type": "string", "description": "advanced_card: their role"},
                    "relationship": {"type": "string", "description": "advanced_card: relationship to user (e.g. 'my dentist')"},
                    "tags": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["format"]
            },
            "side_effect": "write",
            "timeout_ms": 5000
        })).unwrap()
    }

    fn invoke(&self, _ctx: &crate::contracts::CallCtx, args: &Value) -> Result<crate::contracts::ToolResult> {
        let format = args.get("format").and_then(Value::as_str).unwrap_or("simple_note");
        let record = match format {
            "simple_note" => {
                let key = args.get("key").and_then(Value::as_str).unwrap_or("");
                let value = args.get("value").and_then(Value::as_str).unwrap_or("");
                if key.is_empty() {
                    return Ok(crate::contracts::ToolResult::error("simple_note requires 'key' and 'value'"));
                }
                MemoryRecord::simple(key, value)
            }
            "enhanced_note" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    return Ok(crate::contracts::ToolResult::error("enhanced_note requires 'text'"));
                }
                let tags: Vec<String> = args.get("tags")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                MemoryRecord::enhanced(text, tags)
            }
            "json_card" => {
                let path = args.get("path").and_then(Value::as_str).unwrap_or("");
                if path.is_empty() {
                    return Ok(crate::contracts::ToolResult::error("json_card requires 'path' (e.g. 'work.position.title')"));
                }
                // 部分更新模式:指定 update_id 时只改该路径,其余兄弟键不动。
                if let Some(id) = args.get("update_id").and_then(Value::as_str) {
                    let value = args.get("data").cloned().unwrap_or_else(|| args.get("value").cloned().unwrap_or(Value::Null));
                    match self.store.update_json_card(id, path, value) {
                        Ok(()) => return Ok(crate::contracts::ToolResult::ok(format!("updated {path} in {id}"))),
                        Err(e) => return Ok(crate::contracts::ToolResult::error(e.to_string())),
                    }
                }
                let value = args.get("data").cloned().unwrap_or_else(|| args.get("value").cloned().unwrap_or(Value::Null));
                MemoryRecord::json_card(path, value)
            }
            "advanced_card" => {
                let data = args.get("data").cloned().unwrap_or_else(|| args.clone());
                let backstory = args.get("backstory").and_then(Value::as_str).unwrap_or("");
                let person_name = args.get("person_name").and_then(Value::as_str).unwrap_or("");
                let person_role = args.get("person_role").and_then(Value::as_str).unwrap_or("");
                let relationship = args.get("relationship").and_then(Value::as_str).unwrap_or("");
                let category = args.get("tags").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str).unwrap_or("general");
                MemoryRecord::advanced(category, data, backstory, Person { name: person_name.into(), role: person_role.into() }, relationship)
            }
            _ => return Ok(crate::contracts::ToolResult::error(format!("unknown format: {format}"))),
        };
        // hook on_memory_write(source=Model):拒绝则不落库。
        if let Some(allow) = &self.on_write {
            let key = record.content.get("key").and_then(Value::as_str)
                .or(record.content.get("text").and_then(Value::as_str))
                .unwrap_or("");
            let summary = record.search_text();
            if !allow(key, &summary) {
                return Ok(crate::contracts::ToolResult::error("blocked by memory policy hook"));
            }
        }
        self.store.store(&record)?;
        Ok(crate::contracts::ToolResult::ok(format!("stored {} (id: {})", format, record.id)))
    }
}

pub struct MemoryReadTool {
    store: std::sync::Arc<HybridMemoryStore>,
}

impl MemoryReadTool {
    pub fn new(store: std::sync::Arc<HybridMemoryStore>) -> Self {
        MemoryReadTool { store }
    }
}

impl crate::contracts::Tool for MemoryReadTool {
    fn spec(&self) -> crate::contracts::ToolSpec {
        serde_json::from_value(serde_json::json!({
            "name": "memory_read",
            "description": "Search user memories. Can query by text, by person name, by relationship, or by tag.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search text"},
                    "person": {"type": "string", "description": "Filter by person name (advanced cards)"},
                    "relationship": {"type": "string", "description": "Filter by relationship (e.g. 'my dentist')"},
                    "tag": {"type": "string", "description": "Filter by tag/category"},
                    "top_k": {"type": "integer", "default": 5}
                }
            },
            "side_effect": "read",
            "timeout_ms": 3000
        })).unwrap()
    }

    fn invoke(&self, _ctx: &crate::contracts::CallCtx, args: &Value) -> Result<crate::contracts::ToolResult> {
        let top_k = args.get("top_k").and_then(Value::as_u64).unwrap_or(5).min(20) as usize;

        let results = if let Some(person) = args.get("person").and_then(Value::as_str) {
            self.store.recall_by_person(person)?
        } else if let Some(rel) = args.get("relationship").and_then(Value::as_str) {
            self.store.recall_by_relationship(rel)?
        } else if let Some(tag) = args.get("tag").and_then(Value::as_str) {
            self.store.recall_by_tag(tag)?
        } else {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            self.store.recall(query, top_k)?
        };

        if results.is_empty() {
            return Ok(crate::contracts::ToolResult::ok("no matching memories found"));
        }
        let text = results
            .iter()
            .map(|r| {
                let mut line = format!("[{}] ", format_str(r.format));
                match r.format {
                    MemoryFormat::SimpleNote => {
                        line.push_str(&format!(
                            "{} = {}",
                            r.content.get("key").and_then(Value::as_str).unwrap_or("?"),
                            r.content.get("value").and_then(Value::as_str).unwrap_or("?")
                        ));
                    }
                    _ => {
                        line.push_str(&serde_json::to_string(&r.content).unwrap_or_default());
                        if let Some(rel) = &r.relationship {
                            line.push_str(&format!(" (relationship: {rel})"));
                        }
                        if let Some(p) = &r.person {
                            line.push_str(&format!(" (person: {} {})", p.name, p.role));
                        }
                    }
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(crate::contracts::ToolResult::ok(text))
    }
}

// ================================================================ 测试

