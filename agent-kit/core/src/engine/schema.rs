//! 工具参数的 JSON Schema 子集校验。
//!
//! 引擎在调用工具前校验 `ToolSpec.parameters`，把非法参数变成模型可读的
//! `ToolResult::error`（让模型自我修正），而不是把 `null`/错类型直接丢给 `invoke`。
//!
//! 只实现工具 schema 常用关键字：`type` / `required` / `properties` /
//! `additionalProperties` / `enum` / `const` / `items` / `minItems` / `maxItems` /
//! `minLength` / `maxLength` / `minimum` / `maximum` / `anyOf` / `oneOf` / `allOf`。
//! 未实现的关键字（如 `$ref` / `pattern` / `format`）按"不约束"处理——宁可放行交给
//! 工具自己校验，也不因引擎不支持而误拒合法参数。

use serde_json::Value;

/// 校验 `value` 是否符合 `schema`。`schema` 不是对象或为空对象时视为不约束。
pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
    if obj.is_empty() {
        return Ok(());
    }

    // 组合关键字优先：任一/全部通过即可，具体类型检查交给子 schema。
    if let Some(any) = obj.get("anyOf").and_then(Value::as_array) {
        if any.is_empty() {
            return Err("anyOf must contain at least one schema".to_string());
        }
        let mut errors = Vec::new();
        for sub in any {
            match validate(sub, value) {
                Ok(()) => return Ok(()),
                Err(e) => errors.push(e),
            }
        }
        return Err(format!("does not match anyOf ({})", errors.join("; ")));
    }
    if let Some(one) = obj.get("oneOf").and_then(Value::as_array) {
        let mut matched = 0;
        for sub in one {
            if validate(sub, value).is_ok() {
                matched += 1;
            }
        }
        if matched != 1 {
            return Err(format!("expected exactly one oneOf match, got {matched}"));
        }
    }
    if let Some(all) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all {
            validate(sub, value)?;
        }
    }

    if let Some(expected) = obj.get("type") {
        if !type_matches(expected, value) {
            return Err(format!(
                "expected {}, got {}",
                describe_type(expected),
                json_type(value)
            ));
        }
    }

    if let Some(constant) = obj.get("const") {
        if constant != value {
            return Err(format!("expected constant {}", compact(constant)));
        }
    }
    if let Some(choices) = obj.get("enum").and_then(Value::as_array) {
        if !choices.iter().any(|c| c == value) {
            return Err(format!("expected one of {}", compact(&Value::Array(choices.clone()))));
        }
    }

    // 无参工具可能收到 null：按空对象处理，但 required 仍要兜底。
    if value.is_null() && obj.get("type").and_then(Value::as_str) == Some("object") {
        if let Some(required) = obj.get("required").and_then(Value::as_array) {
            if let Some(name) = required.iter().filter_map(Value::as_str).next() {
                return Err(format!("missing required property '{name}'"));
            }
        }
        return Ok(());
    }

    match value {
        Value::Object(map) => {
            if let Some(required) = obj.get("required").and_then(Value::as_array) {
                for name in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(name) {
                        return Err(format!("missing required property '{name}'"));
                    }
                }
            }
            let props = obj.get("properties").and_then(Value::as_object);
            if let Some(props) = props {
                for (name, sub) in props {
                    if let Some(v) = map.get(name) {
                        validate(sub, v).map_err(|e| format!("property '{name}': {e}"))?;
                    }
                }
            }
            if obj.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
                if let Some(props) = props {
                    for key in map.keys() {
                        if !props.contains_key(key) {
                            return Err(format!("unexpected property '{key}'"));
                        }
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(min) = obj.get("minItems").and_then(Value::as_u64) {
                if (items.len() as u64) < min {
                    return Err(format!("expected at least {min} item(s), got {}", items.len()));
                }
            }
            if let Some(max) = obj.get("maxItems").and_then(Value::as_u64) {
                if (items.len() as u64) > max {
                    return Err(format!("expected at most {max} item(s), got {}", items.len()));
                }
            }
            if let Some(item_schema) = obj.get("items") {
                for (i, item) in items.iter().enumerate() {
                    validate(item_schema, item).map_err(|e| format!("item [{i}]: {e}"))?;
                }
            }
        }
        Value::String(s) => {
            let len = s.chars().count() as u64;
            if let Some(min) = obj.get("minLength").and_then(Value::as_u64) {
                if len < min {
                    return Err(format!("expected string length >= {min}, got {len}"));
                }
            }
            if let Some(max) = obj.get("maxLength").and_then(Value::as_u64) {
                if len > max {
                    return Err(format!("expected string length <= {max}, got {len}"));
                }
            }
        }
        Value::Number(n) => {
            if let Some(min) = obj.get("minimum").and_then(Value::as_f64) {
                if n.as_f64().map(|v| v < min).unwrap_or(false) {
                    return Err(format!("expected number >= {min}, got {n}"));
                }
            }
            if let Some(max) = obj.get("maximum").and_then(Value::as_f64) {
                if n.as_f64().map(|v| v > max).unwrap_or(false) {
                    return Err(format!("expected number <= {max}, got {n}"));
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn type_matches(expected: &Value, value: &Value) -> bool {
    match expected {
        Value::String(t) => matches_type(t, value),
        Value::Array(types) => types.iter().any(|t| {
            t.as_str().map(|t| matches_type(t, value)).unwrap_or(false)
        }),
        _ => true,
    }
}

fn matches_type(t: &str, value: &Value) -> bool {
    match t {
        // 模型对无参工具可能发 null：按空对象处理，required 会在后面兜底。
        "object" => value.is_object() || value.is_null(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        _ => true, // 未知 type 不约束
    }
}

fn describe_type(expected: &Value) -> String {
    match expected {
        Value::String(t) => t.clone(),
        Value::Array(ts) => ts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        _ => "value".to_string(),
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn compact(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 160 {
        text.chars().take(160).collect::<String>() + "…"
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::validate;
    use serde_json::json;

    #[test]
    fn empty_schema_accepts_anything() {
        assert!(validate(&json!({}), &json!(null)).is_ok());
        assert!(validate(&json!(null), &json!({"x": 1})).is_ok());
    }

    #[test]
    fn required_and_types_are_enforced() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "count": {"type": "integer"}
            },
            "required": ["name"]
        });
        assert!(validate(&schema, &json!({"name": "ok", "count": 2})).is_ok());
        let err = validate(&schema, &json!({"count": 2})).unwrap_err();
        assert!(err.contains("missing required property 'name'"), "{err}");
        let err = validate(&schema, &json!({"name": 3})).unwrap_err();
        assert!(err.contains("property 'name': expected string"), "{err}");
        let err = validate(&schema, &json!({"name": "x", "count": 2.5})).unwrap_err();
        assert!(err.contains("property 'count': expected integer"), "{err}");
    }

    #[test]
    fn null_is_treated_as_empty_object_for_no_arg_tools() {
        let schema = json!({"type": "object"});
        assert!(validate(&schema, &json!(null)).is_ok());
        let schema = json!({"type": "object", "required": ["x"]});
        assert!(validate(&schema, &json!(null)).is_err());
    }

    #[test]
    fn enum_items_and_bounds() {
        let schema = json!({
            "type": "object",
            "properties": {
                "mode": {"type": "string", "enum": ["fast", "safe"]},
                "tags": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 2}
            }
        });
        assert!(validate(&schema, &json!({"mode": "fast", "tags": ["a"]})).is_ok());
        let err = validate(&schema, &json!({"mode": "other"})).unwrap_err();
        assert!(err.contains("expected one of"), "{err}");
        let err = validate(&schema, &json!({"tags": []})).unwrap_err();
        assert!(err.contains("at least 1 item"), "{err}");
        let err = validate(&schema, &json!({"tags": ["a", "b", "c"]})).unwrap_err();
        assert!(err.contains("at most 2 item"), "{err}");
        let err = validate(&schema, &json!({"tags": [1]})).unwrap_err();
        assert!(err.contains("item [0]: expected string"), "{err}");
    }

    #[test]
    fn any_of_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {"value": {"anyOf": [{"type": "string"}, {"type": "integer"}]}}
        });
        assert!(validate(&schema, &json!({"value": "x"})).is_ok());
        assert!(validate(&schema, &json!({"value": 3})).is_ok());
        assert!(validate(&schema, &json!({"value": true})).is_err());
        assert!(validate(&schema, &json!({"extra": 1})).is_err());
    }

    #[test]
    fn unicode_length_uses_chars_not_bytes() {
        let schema = json!({"type": "string", "maxLength": 2});
        assert!(validate(&schema, &json!("中文")).is_ok());
        assert!(validate(&schema, &json!("中文字")).is_err());
    }
}
