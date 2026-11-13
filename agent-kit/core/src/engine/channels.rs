//! typed channels：会话级结构化协作状态（《深入理解 AI Agent》多 Agent 通信的
//! "typed state channels" 路线）。黑板（team_note）是便签——无 schema 的字符串；
//! 通道是"大状态"——JSON 值 + 可选 schema 校验 + 合并语义（reducer）。
//!
//! - 存储：会话草稿区命名空间 `__channel:<name>`（随检查点持久化、可跨运行共享）。
//! - 合并：`replace`（默认，整值替换）/ `append`（数组追加）/ `merge`（对象浅合并）。
//! - schema：首次写入可声明（最小 JSON-Schema 子集：type/properties/required/items），
//!   后续写入按存储的 schema 校验——模型误用更少，并发写有确定合并语义。
//!
//! 并发：所有写入经 per-Runtime 互斥锁串行化（草稿区 RMW 非原子）。

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::Result;

/// 通道存储的草稿区命名空间前缀。
const NS_PREFIX: &str = "__channel:";

/// 极简 JSON-Schema 子集校验（type / properties / required / items / enum）。
fn validate(v: &Value, schema: &Value, path: &str) -> std::result::Result<(), String> {
    let schema = match schema {
        Value::Null => return Ok(()),
        s @ Value::Object(_) => s,
        _ => return Err(format!("{path}: schema must be an object")),
    };
    if let Some(t) = schema.get("type").and_then(Value::as_str) {
        let ok = match t {
            "object" => v.is_object(),
            "array" => v.is_array(),
            "string" => v.is_string(),
            "number" => v.is_number(),
            "integer" => v.is_i64() || v.is_u64(),
            "boolean" => v.is_boolean(),
            "null" => v.is_null(),
            other => return Err(format!("{path}: unknown schema type '{other}'")),
        };
        if !ok {
            return Err(format!("{path}: expected type '{t}', got {}", type_of(v)));
        }
    }
    if let Some(enum_vals) = schema.get("enum").and_then(Value::as_array) {
        if !enum_vals.contains(v) {
            return Err(format!("{path}: value not in enum"));
        }
    }
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (k, sub) in props {
            if let Some(field) = v.get(k) {
                validate(field, sub, &format!("{path}.{k}"))?;
            }
        }
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for k in required {
            let k = k.as_str().unwrap_or("");
            if !k.is_empty() && v.get(k).is_none() {
                return Err(format!("{path}: missing required field '{k}'"));
            }
        }
    }
    if let Some(items) = schema.get("items") {
        if let Some(arr) = v.as_array() {
            for (i, item) in arr.iter().enumerate() {
                validate(item, items, &format!("{path}[{i}]"))?;
            }
        }
    }
    Ok(())
}

fn type_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        Value::String(_) => "string",
        Value::Number(n) => if n.is_i64() || n.is_u64() { "integer" } else { "number" },
        Value::Bool(_) => "boolean",
    }
}

/// 合并语义（reducer）：按 merge 参数把 value 归并到现有值上。
fn reduce(existing: Option<&Value>, new: Value, merge: &str, path: &str) -> std::result::Result<Value, String> {
    match (merge, existing) {
        ("replace", _) | (_, None) => Ok(new),
        // append：整体数组拼接；对象则按键拼接（同为数组时追加，否则替换）。
        ("append", Some(Value::Array(arr))) => {
            let Some(mut add) = new.as_array().cloned() else {
                return Err(format!("{path}: append requires the new value to be an array"));
            };
            let mut merged = arr.clone();
            merged.append(&mut add);
            Ok(Value::Array(merged))
        }
        ("append", Some(Value::Object(cur))) => {
            let Some(add) = new.as_object() else {
                return Err(format!("{path}: append requires the new value to be an object or array"));
            };
            let mut merged = cur.clone();
            for (k, v) in add {
                match (merged.get(k), v) {
                    (Some(Value::Array(a)), Value::Array(b)) => {
                        let mut m = a.clone();
                        m.extend(b.clone());
                        merged.insert(k.clone(), Value::Array(m));
                    }
                    _ => {
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
            Ok(Value::Object(merged))
        }
        ("merge", Some(Value::Object(cur))) => {
            let Some(add) = new.as_object() else {
                return Err(format!("{path}: merge requires the new value to be an object"));
            };
            let mut merged = cur.clone();
            for (k, v) in add {
                merged.insert(k.clone(), v.clone());
            }
            Ok(Value::Object(merged))
        }
        ("merge", Some(_)) => Err(format!("{path}: merge requires the existing value to be an object")),
        (other, _) => Err(format!("{path}: unknown merge '{other}' (replace/append/merge)")),
    }
}

pub struct ChannelWriteTool {
    /// 会话状态（草稿区）：通道按会话隔离、随检查点持久化。
    state: Arc<crate::engine::state::StateManager>,
    /// 写入互斥（草稿区 RMW 非原子）。同一 Runtime 的写/读共享一把锁。
    lock: Arc<Mutex<()>>,
}

impl ChannelWriteTool {
    pub fn with_lock(state: Arc<crate::engine::state::StateManager>, lock: Arc<Mutex<()>>) -> Self {
        ChannelWriteTool { state, lock }
    }
}

impl Tool for ChannelWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel_write".into(),
            description: "Write a typed channel (session-scoped structured state shared by every agent in the session). First write may declare a JSON schema (subset: type/properties/required/items/enum); later writes are validated against it. Merge: replace (default) / append (arrays) / merge (objects).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Channel name" },
                    "value": { "description": "The value to write (validated against the stored schema)" },
                    "schema": { "type": "object", "description": "Declare/replace the channel schema (first write or schema change)" },
                    "merge": { "type": "string", "enum": ["replace", "append", "merge"], "description": "Merge semantics (default replace)" }
                },
                "required": ["name", "value"]
            }),
            side_effect: SideEffect::Write,
            timeout_ms: 2000,
        }
    }

    fn invoke(&self, ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let Some(name) = args.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) else {
            return Ok(ToolResult::error("missing required argument: name"));
        };
        let Some(value) = args.get("value").cloned() else {
            return Ok(ToolResult::error("missing required argument: value"));
        };
        let merge = args.get("merge").and_then(Value::as_str).unwrap_or("replace").to_string();
        let declared_schema = args.get("schema").cloned();
        let ns = format!("{NS_PREFIX}{name}");
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());

        let existing_doc = self.state.scratch_get(&ctx.session_id, &ns).ok().flatten();
        let (existing_value, stored_schema) = match &existing_doc {
            Some(doc) => (
                doc.get("value").cloned(),
                doc.get("schema").cloned(),
            ),
            None => (None, None),
        };
        // schema：首次声明后固定；显式传入则覆盖（replace 写法）。
        // 校验对象是**合并后**的值——append/merge 的部分写入只含增量。
        let schema = declared_schema.clone().or(stored_schema.clone());
        let merged = match reduce(existing_value.as_ref(), value, &merge, name) {
            Ok(v) => v,
            Err(e) => return Ok(ToolResult::error(e.to_string())),
        };
        if let Some(schema) = &schema {
            if let Err(e) = validate(&merged, schema, name) {
                return Ok(ToolResult::error(format!("schema violation: {e}")));
            }
        }
        let doc = json!({ "value": merged, "schema": schema });
        match self.state.scratch_put(&ctx.session_id, &ns, doc) {
            Ok(()) => Ok(ToolResult::ok(format!(
                "channel '{name}' written (merge={merge})"
            ))),
            Err(e) => Ok(ToolResult::error(format!("channel write failed: {e}"))),
        }
    }
}

pub struct ChannelReadTool {
    state: Arc<crate::engine::state::StateManager>,
    lock: Arc<Mutex<()>>,
}

impl ChannelReadTool {
    pub fn with_lock(state: Arc<crate::engine::state::StateManager>, lock: Arc<Mutex<()>>) -> Self {
        ChannelReadTool { state, lock }
    }
}

impl Tool for ChannelReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel_read".into(),
            description: "Read a typed channel (returns {value, schema} or not-found). Session-scoped shared state.".into(),
            parameters: json!({
                "type": "object",
                "properties": { "name": { "type": "string", "description": "Channel name" } },
                "required": ["name"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 2000,
        }
    }

    fn invoke(&self, ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let Some(name) = args.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) else {
            return Ok(ToolResult::error("missing required argument: name"));
        };
        // 与写共享同一把锁：读到的一定是某次完整写入之后的值（无撕裂读）。
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        match self.state.scratch_get(&ctx.session_id, &format!("{NS_PREFIX}{name}")) {
            Ok(Some(doc)) => Ok(ToolResult::ok(serde_json::to_string(&doc).unwrap_or_default())),
            _ => Ok(ToolResult::error(format!("channel '{name}' not found"))),
        }
    }
}
