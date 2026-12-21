//! 文件编辑三件套：file_read / file_edit / file_write（《深入理解 AI Agent》§5.1.8）。
//!
//! 通用 Agent 最核心的工具集——Coding Agent 的验证过的设计：
//! - file_read：读文件（支持 offset/length 分段读）
//! - file_edit：精确旧串替换（唯一匹配否则报错并给出候选——防呆设计）
//! - file_write：整文件写（写副作用，RBAC 管控需审批）
//!
//! 安全：路径白名单限定工作区。工作区根由装配层解析（manifest `[sandbox.config] workdir` >
//! 环境变量 `AGENT_KIT_WORKDIR` > 进程 cwd）并**注入到工具实例**——每个 Runtime 携带自己的
//! 工作区，同一进程多 Runtime 互不影响。拒绝绝对路径穿越与 `..` 逃逸；
//! 目标路径经 canonicalize 校验真实位置（防符号链接逃逸，含悬空链接——拒绝跟随）。

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

/// 工具结果的最大返回长度（超出截断并提示用 offset 读后续）。
const MAX_READ: usize = 64 * 1024;

/// 工作区根 + 其规范化形式（构造时解析一次）。每个 Runtime 一份，随工具实例持有。
#[derive(Clone, Debug)]
pub struct Workspace {
    pub(crate) root: PathBuf,
    canonical_root: PathBuf,
}

impl Workspace {
    /// 以显式目录构造（测试/嵌入用；生产走 `resolve`）。
    pub fn from_dir(dir: impl Into<PathBuf>) -> Self {
        Self::resolve(Some(dir.into().to_string_lossy().as_ref()))
    }

    /// 解析工作区根：显式传入（manifest config）> `AGENT_KIT_WORKDIR` > 进程 cwd。
    pub fn resolve(explicit: Option<&str>) -> Self {
        let root = explicit
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| std::env::var("AGENT_KIT_WORKDIR").ok().map(PathBuf::from))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
        Workspace { root, canonical_root }
    }

    /// 校验相对路径并解析为绝对路径：拒绝绝对路径与 `..`；目标经 canonicalize
    /// 校验真实位置在规范化工作区内（防止工作区内符号链接指向外部）。
    fn resolve_within(&self, rel: &str) -> Result<PathBuf> {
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
        let target = self.root.join(p);
        // 逐级向上找最深已存在的祖先做 canonicalize（新文件/新目录还没有实体），
        // 其余未存在部分按字面拼接——符号链接只能在已存在部分逃逸，会被前缀检查拦下。
        // 存在性必须用 symlink_metadata 判定（而不是 exists()）：悬空符号链接的
        // exists() 为 false，会被误当成"待创建的新文件"字面拼回，随后的 fs::write
        // 会跟随链接在**工作区外**创建目标（逃逸）；按"有实体（含悬空链接）"停下，
        // 悬空链接 canonicalize 失败即整体拒绝。
        let mut suffix: Vec<std::ffi::OsString> = vec![];
        let mut ancestor = target.clone();
        while ancestor.symlink_metadata().is_err() {
            match ancestor.parent() {
                Some(parent) => {
                    if let Some(name) = ancestor.file_name() {
                        suffix.push(name.to_os_string());
                    }
                    ancestor = parent.to_path_buf();
                }
                None => break,
            }
        }
        let canonical = ancestor.canonicalize().map_err(|_| {
            // 有实体（symlink_metadata 成功）却无法 canonicalize：悬空符号链接。
            AgentError::Tool(format!("path '{rel}' is a dangling symlink; refusing to follow"))
        })?;
        if !canonical.starts_with(&self.canonical_root) {
            return Err(AgentError::Tool(format!(
                "path '{rel}' escapes the workspace (symlink?)"
            )));
        }
        let mut full = canonical;
        for c in suffix.into_iter().rev() {
            full.push(c);
        }
        Ok(full)
    }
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

pub struct FileReadTool {
    pub(crate) ws: Workspace,
}

impl FileReadTool {
    pub fn new(ws: Workspace) -> Self {
        FileReadTool { ws }
    }
}

impl Tool for FileReadTool {
    fn spec(&self) -> ToolSpec {
        read_spec()
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        use std::io::{Read, Seek, SeekFrom};
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let length = args.get("length").and_then(Value::as_u64).unwrap_or(MAX_READ as u64) as usize;

        let full = match self.ws.resolve_within(path) {
            Ok(p) => p,
            Err(e) => return Ok(ToolResult::error(e.to_string())),
        };
        let mut file = match std::fs::File::open(&full) {
            Ok(f) => f,
            Err(e) => return Ok(ToolResult::error(format!("cannot read '{path}': {e}"))),
        };
        let total_len = match file.metadata() {
            Ok(m) => m.len() as usize,
            Err(e) => return Ok(ToolResult::error(format!("cannot read '{path}': {e}"))),
        };
        if offset >= total_len {
            return Ok(ToolResult::error(format!(
                "offset {offset} beyond file length {total_len}; use offset 0 to read from start"
            )));
        }
        // 按需 seek + 有界读取（最多前向回探 3 字节 + length + 后向延展 3 字节以对齐 UTF-8 字符边界），
        // 避免对超大文件调用 read_to_string 造成整文件内存峰值。
        let seek_start = offset.saturating_sub(3);
        let delta = offset - seek_start;
        let read_cap = delta.saturating_add(length).saturating_add(4).min(total_len - seek_start);
        if let Err(e) = file.seek(SeekFrom::Start(seek_start as u64)) {
            return Ok(ToolResult::error(format!("cannot read '{path}': {e}")));
        }
        let mut buf = Vec::with_capacity(read_cap.min(MAX_READ + 8));
        if let Err(e) = file.take(read_cap as u64).read_to_end(&mut buf) {
            return Ok(ToolResult::error(format!("cannot read '{path}': {e}")));
        }
        let mut start_rel = delta.min(buf.len());
        while start_rel > 0 && (buf[start_rel] & 0xC0) == 0x80 {
            start_rel -= 1;
        }
        let mut end_rel = delta.saturating_add(length).min(buf.len());
        while end_rel < buf.len() && (buf[end_rel] & 0xC0) == 0x80 {
            end_rel += 1;
        }
        let slice = match std::str::from_utf8(&buf[start_rel..end_rel]) {
            Ok(s) => s,
            Err(e) => return Ok(ToolResult::error(format!("cannot read '{path}': invalid UTF-8 ({e})"))),
        };
        let end = seek_start + end_rel;
        let truncated = end < total_len;
        let mut text = String::from(slice);
        if truncated {
            text.push_str(&format!("\n\n[truncated at byte {end}; file has {total_len} bytes total; use offset={end} to read more]"));
        }
        Ok(ToolResult::ok(text))
    }
}

pub struct FileEditTool {
    pub(crate) ws: Workspace,
}

impl FileEditTool {
    pub fn new(ws: Workspace) -> Self {
        FileEditTool { ws }
    }
}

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
        let full = match self.ws.resolve_within(path) {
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
/// 按**字符**比较——字节窗口切片 `&content[i..i+n]` 在多字节 UTF-8 内容
/// （中文文件 + 拼错的 old_string）上会 panic，打掉整个基座。
fn find_closest(content: &str, old: &str) -> Option<String> {
    let target: Vec<char> = old.chars().take(40).collect();
    if target.is_empty() {
        return None;
    }
    let chars: Vec<char> = content.chars().collect();
    if chars.len() < target.len() {
        return None;
    }
    let mut best: Option<(usize, usize)> = None; // (汉明距离, 起始字符下标)
    for start in 0..=(chars.len() - target.len()) {
        let dist = target
            .iter()
            .zip(&chars[start..start + target.len()])
            .filter(|(a, b)| a != b)
            .count();
        if best.is_none_or(|(d, _)| dist < d) {
            best = Some((dist, start));
        }
    }
    best.map(|(_, s)| chars[s..s + target.len()].iter().collect())
}

pub struct FileWriteTool {
    pub(crate) ws: Workspace,
}

impl FileWriteTool {
    pub fn new(ws: Workspace) -> Self {
        FileWriteTool { ws }
    }
}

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

        let full = match self.ws.resolve_within(path) {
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

    thread_local! {
        static TEST_WORKDIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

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
        let tool = FileReadTool { ws: Workspace::from_dir(&dir) };
        let result = tool.invoke(&ctx(), &json!({"path": "hello.txt"})).unwrap();
        assert!(!result.is_error);
        assert!(result.content.contains("Hello, World!"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_read_rejects_path_traversal() {
        let dir = setup_workspace();
        let tool = FileReadTool { ws: Workspace::from_dir(&dir) };
        let result = tool.invoke(&ctx(), &json!({"path": "../../etc/passwd"})).unwrap();
        assert!(result.is_error);
        assert!(result.content.contains("not allowed"));
    }

    #[test]
    fn file_edit_replaces_unique_match() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        let tool = FileEditTool { ws: Workspace::from_dir(&dir) };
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
        let tool = FileEditTool { ws: Workspace::from_dir(&dir) };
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
        let tool = FileEditTool { ws: Workspace::from_dir(&dir) };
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
        let tool = FileWriteTool { ws: Workspace::from_dir(&dir) };
        let r1 = tool.invoke(&ctx(), &json!({"path": "new/file.txt", "content": "created"})).unwrap();
        assert!(!r1.is_error);
        assert!(dir.join("new/file.txt").exists());
        let r2 = tool.invoke(&ctx(), &json!({"path": "new/file.txt", "content": "overwritten"})).unwrap();
        assert!(!r2.is_error);
        assert_eq!(std::fs::read_to_string(dir.join("new/file.txt")).unwrap(), "overwritten");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn file_write_rejects_dangling_symlink_escape() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        let outside = std::env::temp_dir().join(format!("akit-escape-{}-{}", std::process::id(),
            format!("{:?}", std::thread::current().id()).chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse::<u64>().unwrap_or(0) % 1_000_000));
        let _ = std::fs::remove_file(&outside);
        // 悬空符号链接：目标不存在——exists() 为 false，曾被误判为"待创建的新文件"
        // 字面拼回，写入时跟随链接在工作区外创建目标（逃逸）。
        std::os::unix::fs::symlink(&outside, dir.join("evil")).unwrap();
        let tool = FileWriteTool { ws: Workspace::from_dir(&dir) };
        let r = tool.invoke(&ctx(), &json!({"path": "evil", "content": "pwned"})).unwrap();
        assert!(r.is_error, "{}", r.content);
        assert!(r.content.contains("dangling symlink"), "{}", r.content);
        assert!(!outside.exists(), "悬空链接目标不得被创建");
        // 路径中段的悬空链接同样拒绝（`sub` 是悬空链接 → 不可 canonicalize）
        std::os::unix::fs::symlink(outside.join("missing-target"), dir.join("sub")).unwrap();
        let r2 = tool.invoke(&ctx(), &json!({"path": "sub/evil", "content": "pwned"})).unwrap();
        assert!(r2.is_error, "路径中段的悬空链接同样拒绝: {}", r2.content);
        assert!(!outside.join("missing-target").exists());
        let _ = std::fs::remove_file(dir.join("evil"));
        let _ = std::fs::remove_file(dir.join("sub"));
        std::fs::remove_dir_all(&dir).ok();
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn file_read_offset_on_multibyte_content_never_panics() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        // 中文文件：字节 1 落在多字节字符内部——旧实现直接切片 panic
        let cjk = "中文内容用于边界测试".repeat(30);
        std::fs::write(dir.join("cjk.txt"), &cjk).unwrap();
        let tool = FileReadTool { ws: Workspace::from_dir(&dir) };
        for offset in [1usize, 2, 4, 5, 7] {
            let r = tool.invoke(&ctx(), &json!({"path": "cjk.txt", "offset": offset, "length": 10})).unwrap();
            assert!(!r.is_error, "offset={offset}: {}", r.content);
        }
        // offset+length 溢出防护：极大 offset 也不 panic（beyond-length 报错）
        let r = tool.invoke(&ctx(), &json!({"path": "cjk.txt", "offset": u64::MAX / 2, "length": 10})).unwrap();
        assert!(r.is_error, "{}", r.content);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_edit_hint_on_cjk_content_never_panics() {
        let _g = TEST_LOCK.lock().unwrap();
        let dir = setup_workspace();
        std::fs::write(dir.join("cjk.txt"), "部署服务到生产环境并验证健康检查通过\n回滚脚本已就绪\n").unwrap();
        let tool = FileEditTool { ws: Workspace::from_dir(&dir) };
        // 中文内容 + 拼错的 old_string：旧实现按字节窗口切片 panic
        let r = tool.invoke(&ctx(), &json!({
            "path": "cjk.txt", "old_string": "部署服务到生产环境并验证健康检查不通过", "new_string": "x"
        })).unwrap();
        assert!(r.is_error);
        assert!(r.content.contains("not found"), "{}", r.content);
        std::fs::remove_dir_all(&dir).ok();
    }
}
