//! 文件编辑三件套：file_read / file_edit / file_write（《深入理解 AI Agent》§5.1.8）。
//!
//! 通用 Agent 最核心的工具集——Coding Agent 的验证过的设计：
//! - file_read：读文件（支持 offset/length 分段读）
//! - file_edit：精确旧串替换（唯一匹配否则报错并给出候选——防呆设计）
//! - file_write：整文件写（写副作用，RBAC 管控需审批）
//!
//! 安全：路径白名单限定工作区。工作区根优先级：测试覆盖(thread_local) >
//! manifest `[sandbox.config] workdir` > 环境变量 `AGENT_KIT_WORKDIR` > 进程 cwd。
//! 拒绝绝对路径穿越与 `..` 逃逸。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

/// 工具结果的最大返回长度（超出截断并提示用 offset 读后续）。
const MAX_READ: usize = 64 * 1024;

/// manifest `[sandbox.config] workdir` 的运行时覆盖（Runtime::build 装配时设置一次）。
static WORKDIR_OVERRIDE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// 设置 manifest 声明的工作区根（`sandbox.config.workdir`）。装配层调用；重复调用以最后一次为准。
pub fn set_workdir_override(dir: impl Into<PathBuf>) {
    *WORKDIR_OVERRIDE.write().expect("workdir override poisoned") = Some(dir.into());
}

/// 清除 manifest 工作区覆盖（测试隔离用）。
pub fn clear_workdir_override() {
    *WORKDIR_OVERRIDE.write().expect("workdir override poisoned") = None;
}

/// 当前工作区根。文件三件套与 coding 工具共用。
pub fn workdir() -> PathBuf {
    if let Some(p) = TEST_WORKDIR.with(|t| t.borrow().clone()) {
        return p;
    }
    if let Some(p) = WORKDIR_OVERRIDE.read().expect("workdir override poisoned").clone() {
        return p;
    }
    std::env::var("AGENT_KIT_WORKDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default())
}

thread_local! {
    /// 测试用的工作区覆盖（避免进程级 env 竞态；优先级最高）。
    static TEST_WORKDIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// 校验路径：必须在工作区内，拒绝绝对路径与 `..` 逃逸。
fn resolve_path(rel: &str) -> Result<PathBuf> {
    if rel.is_empty() {
        return Err(AgentError::Tool("path must not be empty".into()));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(AgentError::Tool(format!("absolute paths not allowed: {rel}")));
    }
    for comp in p.components() {
        if let std::path::Component::ParentDir = comp {
            return Err(AgentError::Tool(format!("'..' not allowed in path: {rel}")));
        }
    }
    Ok(workdir().join(p))
}

fn read_spec() -> ToolSpec {
    ToolSpec {
        name: "file_read".into(),
        description: "Read a file from the workspace. Returns the text content; use offset/length for large files.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Relative path within the workspace" },
                "offset": { "type": "integer", "description": "Byte offset to start reading from (default 0)" },
                "length": { "type": "integer", "description": "Max bytes to read (default 64KB)" }
            },
            "required": ["path"]
        }),
        side_effect: SideEffect::Read,
        timeout_ms: 5000,
    }
}

pub struct FileReadTool;

impl Tool for FileReadTool {
    fn spec(&self) -> ToolSpec {
        read_spec()
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let length = args.get("length").and_then(Value::as_u64).unwrap_or(MAX_READ as u64) as usize;

        let full = match resolve_path(path) {
            Ok(p) => p,
            Err(e) => return Ok(ToolResult::error(e.to_string())),
        };
        let content = match std::fs::read_to_string(&full) {
            Ok(c) => c,
            Err(e) => return Ok(ToolResult::error(format!("cannot read '{path}': {e}"))),
        };

        if offset >= content.len() {
            return Ok(ToolResult::error(format!(
                "offset {offset} beyond file length {}; use offset 0 to read from start",
                content.len()
            )));
        }
        let end = (offset + length).min(content.len());
        let slice = &content[offset..end];
        let truncated = end < content.len();
        let mut text = String::from(slice);
        if truncated {
            text.push_str(&format!("\n\n[truncated at byte {end}; file has {} bytes total; use offset={end} to read more]", content.len()));
        }
        Ok(ToolResult::ok(text))
    }
}

pub struct FileEditTool;

impl Tool for FileEditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "file_edit".into(),
            description: "Replace an exact string in a file. The old_string must appear exactly once (poka-yoke: prevents accidental multi-replace). Returns an error with closest match if not found or ambiguous.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path within the workspace" },
                    "old_string": { "type": "string", "description": "The exact text to replace (must be unique in the file)" },
                    "new_string": { "type": "string", "description": "The replacement text" }
                },
                "required": ["path", "old_string", "new_string"]
            }),
            side_effect: SideEffect::Write,
            timeout_ms: 5000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let old = args.get("old_string").and_then(Value::as_str).unwrap_or("");
        let new = args.get("new_string").and_then(Value::as_str).unwrap_or("");

        if old.is_empty() {
            return Ok(ToolResult::error("old_string must not be empty (use file_write for full rewrite)"));
        }
        let full = match resolve_path(path) {
            Ok(p) => p,
            Err(e) => return Ok(ToolResult::error(e.to_string())),
        };
        let content = match std::fs::read_to_string(&full) {
            Ok(c) => c,
            Err(e) => return Ok(ToolResult::error(format!("cannot read '{path}': {e}"))),
        };

        // 防呆：必须唯一匹配
        let count = content.matches(old).count();
        match count {
            0 => {
                // 找不到时给出最接近的候选（帮助模型自我修正）
                let hint = find_closest(&content, old);
                Ok(ToolResult::error(format!(
                    "old_string not found in '{path}'. {}",
                    hint.map(|h| format!("Did you mean: {h:?}")).unwrap_or_else(|| "Check the exact text.".into())
                )))
            }
            1 => {
                let edited = content.replacen(old, new, 1);
                std::fs::write(&full, &edited)
                    .map_err(|e| AgentError::Tool(format!("cannot write '{path}': {e}")))?;
                Ok(ToolResult::ok(format!("replaced 1 occurrence in '{path}' ({} → {} bytes)", content.len(), edited.len())))
            }
            n => Ok(ToolResult::error(format!(
                "old_string appears {n} times in '{path}' (must be exactly 1). Add surrounding context to disambiguate."
            ))),
        }
    }
}

/// 在文件中找到与 old_string 最接近的片段（用于错误提示）。
fn find_closest(content: &str, old: &str) -> Option<String> {
    let target_len = old.len().min(80);
    let mut best: Option<(usize, &str)> = None;
    for i in 0..content.len().saturating_sub(target_len) {
        let window = &content[i..i + target_len];
        let dist = hamming(window, &old[..target_len.min(old.len())]);
        if best.is_none() || dist < best.unwrap().0 {
            best = Some((dist, window));
        }
    }
    best.map(|(_, w)| w.chars().take(40).collect())
}

fn hamming(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).map(|(x, y)| if x == y { 0 } else { 1 }).sum()
}

pub struct FileWriteTool;

impl Tool for FileWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "file_write".into(),
            description: "Write content to a file (full rewrite). Creates the file and parent directories if needed. This is a write operation requiring approval.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path within the workspace" },
                    "content": { "type": "string", "description": "The full file content" }
                },
                "required": ["path", "content"]
            }),
            side_effect: SideEffect::Write,
            timeout_ms: 10000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let content = args.get("content").and_then(Value::as_str).unwrap_or("");

        let full = match resolve_path(path) {
            Ok(p) => p,
            Err(e) => return Ok(ToolResult::error(e.to_string())),
        };
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| AgentError::Tool(format!("cannot create dir: {e}")))?;
        }
        std::fs::write(&full, content)
            .map_err(|e| AgentError::Tool(format!("cannot write '{path}': {e}")))?;
        Ok(ToolResult::ok(format!("wrote {} bytes to '{}'", content.len(), path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::Tool;

    fn ctx() -> CallCtx {
        CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] }
    }

    fn setup_workspace() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("workspace-{}-{}", std::process::id(),
            format!("{:?}", std::thread::current().id()).chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse::<u64>().unwrap_or(0) % 1_000_000));
        std::fs::create_dir_all(&dir).unwrap();
        TEST_WORKDIR.with(|t| *t.borrow_mut() = Some(dir.clone()));
        std::fs::write(dir.join("hello.txt"), "Hello, World!\nSecond line here.").unwrap();
        dir
    }

    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn file_read_returns_content() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        let tool = FileReadTool;
        let result = tool.invoke(&ctx(), &json!({"path": "hello.txt"})).unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("Hello, World!"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_read_rejects_path_traversal() {
        let _dir = setup_workspace();
        let tool = FileReadTool;
        let result = tool.invoke(&ctx(), &json!({"path": "../../etc/passwd"})).unwrap();
        assert!(result.is_error);
        assert!(result.content.contains("not allowed"));
    }

    #[test]
    fn file_edit_replaces_unique_match() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        let tool = FileEditTool;
        let result = tool.invoke(&ctx(), &json!({
            "path": "hello.txt",
            "old_string": "World",
            "new_string": "Agent Kit"
        })).unwrap();
        assert!(!result.is_error);
        let updated = std::fs::read_to_string(dir.join("hello.txt")).unwrap();
        assert!(updated.contains("Hello, Agent Kit!"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_edit_rejects_multiple_matches() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        std::fs::write(dir.join("dup.txt"), "line\nline\nline").unwrap();
        let tool = FileEditTool;
        let result = tool.invoke(&ctx(), &json!({
            "path": "dup.txt", "old_string": "line", "new_string": "x"
        })).unwrap();
        assert!(result.is_error);
        assert!(result.content.contains("3 times"), "{}", result.content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_edit_gives_hint_when_not_found() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        let tool = FileEditTool;
        let result = tool.invoke(&ctx(), &json!({
            "path": "hello.txt", "old_string": "Wrld", "new_string": "x"
        })).unwrap();
        assert!(result.is_error);
        assert!(result.content.contains("not found"), "{}", result.content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_write_creates_and_overwrites() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        let tool = FileWriteTool;
        let r1 = tool.invoke(&ctx(), &json!({"path": "new/file.txt", "content": "created"})).unwrap();
        assert!(!r1.is_error);
        assert!(dir.join("new/file.txt").exists());
        let r2 = tool.invoke(&ctx(), &json!({"path": "new/file.txt", "content": "overwritten"})).unwrap();
        assert!(!r2.is_error);
        assert_eq!(std::fs::read_to_string(dir.join("new/file.txt")).unwrap(), "overwritten");
        std::fs::remove_dir_all(&dir).ok();
    }
}
