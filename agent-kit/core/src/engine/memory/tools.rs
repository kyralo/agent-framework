//! 记忆内置工具：memory_write / memory_read。

use serde_json::Value;

use super::record::{format_str, MemoryFormat, MemoryRecord, Person};
use super::store::HybridMemoryStore;

use crate::error::Result;

pub struct MemoryWriteTool {
    store: std::sync::Arc<HybridMemoryStore>,
    /// hook 列表(source=Model):模型经本工具写入时逐个过 `on_memory_write`,
    /// 任一拒绝即不落库。装配期注入——不接的话 Model 来源会绕过记忆隐私策略。
    hooks: Vec<std::sync::Arc<dyn crate::contracts::Hook>>,
}

impl MemoryWriteTool {
    pub fn new(store: std::sync::Arc<HybridMemoryStore>) -> Self {
        MemoryWriteTool { store, hooks: vec![] }
    }

    pub fn with_hooks(store: std::sync::Arc<HybridMemoryStore>, hooks: Vec<std::sync::Arc<dyn crate::contracts::Hook>>) -> Self {
        MemoryWriteTool { store, hooks }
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

    fn invoke(&self, ctx: &crate::contracts::CallCtx, args: &Value) -> Result<crate::contracts::ToolResult> {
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
        // hook on_memory_write(source=Model):任一 hook 拒绝则不落库。
        let key = record.content.get("key").and_then(Value::as_str)
            .or(record.content.get("text").and_then(Value::as_str))
            .unwrap_or("");
        let summary = record.search_text();
        for hook in &self.hooks {
            if let Err(e) = hook.on_memory_write(ctx, crate::contracts::MemorySource::Model, key, &summary) {
                return Ok(crate::contracts::ToolResult::error(format!("blocked by memory policy hook: {e}")));
            }
        }
        self.store.store(&record)?;
        Ok(crate::contracts::ToolResult::ok(format!("stored {} (id: {})", format, record.id)))
    }
}

pub struct MemoryReadTool {
    store: std::sync::Arc<HybridMemoryStore>,
    /// hook 列表:召回结果出站前逐个过 `on_memory_read`(可移除条目——出站脱敏/租户过滤)。
    hooks: Vec<std::sync::Arc<dyn crate::contracts::Hook>>,
}

impl MemoryReadTool {
    pub fn new(store: std::sync::Arc<HybridMemoryStore>) -> Self {
        MemoryReadTool { store, hooks: vec![] }
    }

    pub fn with_hooks(store: std::sync::Arc<HybridMemoryStore>, hooks: Vec<std::sync::Arc<dyn crate::contracts::Hook>>) -> Self {
        MemoryReadTool { store, hooks }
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

    fn invoke(&self, ctx: &crate::contracts::CallCtx, args: &Value) -> Result<crate::contracts::ToolResult> {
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

        // hook on_memory_read:出站过滤(脱敏/租户过滤)。hook 契约操作字符串行——
        // 先把每条记录格式化成输出行,过 hook(可移除),再按存留行回填记录。
        let mut lines: Vec<String> = results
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
            .collect();
        for hook in &self.hooks {
            hook.on_memory_read(ctx, args.get("query").and_then(Value::as_str).unwrap_or(""), &mut lines);
        }

        if lines.is_empty() {
            return Ok(crate::contracts::ToolResult::ok("no matching memories found"));
        }
        // hook 可能移除条目:只保留仍存在的行,并保持 hook 返回的顺序。
        let kept: Vec<&String> = lines.iter().collect();
        let text = results
            .iter()
            .filter_map(|r| {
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
                kept.iter().any(|k| **k == line).then_some(line)
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(crate::contracts::ToolResult::ok(text))
    }
}

// ================================================================ 测试


// ================================================================ 槽位扩展版记忆工具

/// memory 槽位被扩展接管时的 `memory_write`：简单 key/value 语义直连槽位实现——
/// json_card/advanced_card 是 HybridMemoryStore 专属格式，远端实现自行设计存储形状。
/// Model 来源的写入仍逐个过 `on_memory_write` hook。
pub struct SlotMemoryWriteTool {
    store: std::sync::Arc<dyn crate::contracts::MemoryStore>,
    hooks: Vec<std::sync::Arc<dyn crate::contracts::Hook>>,
}

impl SlotMemoryWriteTool {
    pub fn new(store: std::sync::Arc<dyn crate::contracts::MemoryStore>, hooks: Vec<std::sync::Arc<dyn crate::contracts::Hook>>) -> Self {
        SlotMemoryWriteTool { store, hooks }
    }
}

impl crate::contracts::Tool for SlotMemoryWriteTool {
    fn spec(&self) -> crate::contracts::ToolSpec {
        serde_json::from_value(serde_json::json!({
            "name": "memory_write",
            "description": "Store a memory about the user (key/value).",
            "parameters": {
                "type": "object",
                "properties": {
                    "key": {"type": "string"},
                    "value": {"type": "string"}
                },
                "required": ["key", "value"]
            },
            "side_effect": "write",
            "timeout_ms": 5000
        })).unwrap()
    }

    fn invoke(&self, ctx: &crate::contracts::CallCtx, args: &Value) -> Result<crate::contracts::ToolResult> {
        let Some(key) = args.get("key").and_then(Value::as_str).filter(|k| !k.is_empty()) else {
            return Ok(crate::contracts::ToolResult::error("memory_write requires a non-empty 'key'"));
        };
        let value = args.get("value").and_then(Value::as_str).unwrap_or("");
        for hook in &self.hooks {
            if let Err(e) = hook.on_memory_write(ctx, crate::contracts::MemorySource::Model, key, value) {
                return Ok(crate::contracts::ToolResult::error(format!("blocked by memory policy hook: {e}")));
            }
        }
        match self.store.remember(key, value) {
            Ok(()) => Ok(crate::contracts::ToolResult::ok(format!("stored {key}"))),
            Err(e) => Ok(crate::contracts::ToolResult::error(e.to_string())),
        }
    }
}

/// memory 槽位被扩展接管时的 `memory_read`：召回结果经 `on_memory_read` 出站过滤。
pub struct SlotMemoryReadTool {
    store: std::sync::Arc<dyn crate::contracts::MemoryStore>,
    hooks: Vec<std::sync::Arc<dyn crate::contracts::Hook>>,
}

impl SlotMemoryReadTool {
    pub fn new(store: std::sync::Arc<dyn crate::contracts::MemoryStore>, hooks: Vec<std::sync::Arc<dyn crate::contracts::Hook>>) -> Self {
        SlotMemoryReadTool { store, hooks }
    }
}

impl crate::contracts::Tool for SlotMemoryReadTool {
    fn spec(&self) -> crate::contracts::ToolSpec {
        serde_json::from_value(serde_json::json!({
            "name": "memory_read",
            "description": "Search user memories (simple query match; the HybridMemoryStore variant adds person/tag filters when AGENT_KIT_MEMORY is on).",
            "parameters": {
                "type": "object",
                "properties": { "query": {"type": "string"} }
            },
            "side_effect": "read",
            "timeout_ms": 3000
        })).unwrap()
    }

    fn invoke(&self, ctx: &crate::contracts::CallCtx, args: &Value) -> Result<crate::contracts::ToolResult> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let mut results = self.store.recall(query)?;
        for hook in &self.hooks {
            hook.on_memory_read(ctx, query, &mut results);
        }
        if results.is_empty() {
            return Ok(crate::contracts::ToolResult::ok("no matching memories found"));
        }
        Ok(crate::contracts::ToolResult::ok(results.join("\n")))
    }
}
