//! 大结果的溢盘存储：超过阈值（`limits.result_ref_bytes`）的工具结果写入文件，
//! 历史里只留摘要与引用，模型经内置的 `read_reference` 工具按需读取。
//! 这同时落实上下文工程里"长输出按需读取"的原则。

use std::fs;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::contracts::{CallCtx, ResultRef, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

/// 单次读取的上限：引用本意是按需取片段，不该把上下文重新撑爆。
const MAX_READ: usize = 256 * 1024;

pub struct BlobStore {
    dir: PathBuf,
}

impl BlobStore {
    thread_local! {
        /// 测试用目录覆盖(避免进程级 env 竞态)。
        static TEST_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    /// 测试注入目录(thread-local,不污染进程 env)。
    pub fn set_test_dir(dir: impl Into<PathBuf>) {
        Self::TEST_DIR.with(|t| *t.borrow_mut() = Some(dir.into()));
    }

    pub fn new(dir: impl Into<PathBuf>) -> Self {
        BlobStore { dir: dir.into() }
    }

    /// 目录优先级：
    /// 1. `AGENT_KIT_BLOB_DIR`（显式目录，可直接指向 tmpfs，如 `/dev/shm/agent-kit-blobs`）；
    /// 2. `AGENT_KIT_STATE_DIR`（缺省 `./.agent-kit-state`）下的 `blobs/`。
    ///
    /// 把 blob 目录与 state 目录分开，才能只把易失的大载荷放到内存盘，
    /// 而 sqlite 检查点/事件日志仍留在持久磁盘。
    pub fn from_env() -> Self {
        // 测试注入的是 state 根（与原语义一致），仍追加 blobs/ 子目录。
        if let Some(root) = Self::TEST_DIR.with(|t| t.borrow().clone()) {
            return Self::new(root.join("blobs"));
        }
        let state_dir = PathBuf::from(
            std::env::var("AGENT_KIT_STATE_DIR").unwrap_or_else(|_| ".agent-kit-state".to_string()),
        );
        let blob_dir = std::env::var("AGENT_KIT_BLOB_DIR").ok();
        Self::new(resolve_blob_dir(&state_dir, blob_dir.as_deref()))
    }

    fn path_of(&self, id: &str) -> Result<PathBuf> {
        let safe = id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            .then_some(id)
            .ok_or_else(|| AgentError::Storage(format!("invalid reference id '{id}'")))?;
        Ok(self.dir.join(format!("{safe}.txt")))
    }

    /// 把内容溢盘，返回引用。失败时调用方应保留原文（fail-open，不因落盘失败丢结果）。
    pub fn spill(&self, content: &str) -> Result<ResultRef> {
        let reference = ResultRef::of(content);
        let path = self.path_of(&reference.id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| AgentError::Storage(format!("cannot create {}: {e}", parent.display())))?;
        }
        fs::write(&path, content)
            .map_err(|e| AgentError::Storage(format!("cannot write {}: {e}", path.display())))?;
        Ok(reference)
    }

    /// 扫描 blobs 目录,删除不被任何活跃 RunState 引用的孤儿文件。
    /// `active_refs`: 当前内存/存储中全部 run 的历史里出现的引用 id 集合。
    /// 由装配后在后台调用(基座启动时做一次全量回收)。
    pub fn cleanup_orphans(&self, active_refs: &std::collections::BTreeSet<String>) -> Result<usize> {
        let Ok(entries) = fs::read_dir(&self.dir) else { return Ok(0) };
        let mut removed = 0;
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let id = name.strip_suffix(".txt").unwrap_or(&name).to_string();
            if !active_refs.contains(&id) && fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
        if removed > 0 {
            eprintln!("[blobs] cleanup: removed {removed} orphan file(s)");
        }
        Ok(removed)
    }

    /// 从 RunState 的消息历史中提取全部溢盘引用 id(用于 cleanup_orphans 的输入)。
    pub fn refs_in_state(state: &crate::contracts::RunState) -> Vec<String> {
        let mut ids = Vec::new();
        for m in &state.messages {
            // 引用出现在两类位置:溢盘摘要文本(stored as reference b-xx)与 notes 里的提示
            let text = &m.content;
            let mut rest = text.as_str();
            while let Some(pos) = rest.find("b-") {
                rest = &rest[pos..];
                let id: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
                if id.len() > 10 {  // b- + 至少 16 hex
                    ids.push(id);
                }
                rest = &rest[2.min(rest.len())..];
            }
        }
        ids
    }

    pub fn read(&self, id: &str) -> Result<String> {
        let path = self.path_of(id)?;
        let text = fs::read_to_string(&path)
            .map_err(|e| AgentError::Storage(format!("cannot read reference '{id}': {e}")))?;
        if text.len() > MAX_READ {
            // 字节上限截断回落到 UTF-8 字符边界——字节切片在多字节字符内部会 panic
            // （中文 blob + 256KB 上限即触发）。
            let shown = crate::engine::truncate_utf8(&text, MAX_READ);
            Ok(format!("{}…[{} of {} bytes shown]", shown, shown.len(), text.len()))
        } else {
            Ok(text)
        }
    }
}

/// 纯函数：解析 blob 目录（显式目录优先；空白值视为未设置）。
fn resolve_blob_dir(state_dir: &std::path::Path, blob_dir: Option<&str>) -> PathBuf {
    match blob_dir.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => state_dir.join("blobs"),
    }
}

/// 历史摘要文本：模型据此知道有大结果可按需读取。
pub fn summary_text(reference: &ResultRef) -> String {
    format!(
        "[tool result too large ({} bytes); stored as reference {}; call the read_reference tool with {{\"id\":\"{}\"}} to view it]",
        reference.size, reference.id, reference.id
    )
}

/// 内置的按需读取工具：读取溢盘的大结果。
pub struct ReadReferenceTool {
    store: std::sync::Arc<BlobStore>,
}

impl ReadReferenceTool {
    pub fn new(store: std::sync::Arc<BlobStore>) -> Self {
        ReadReferenceTool { store }
    }
}

impl Tool for ReadReferenceTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_reference".to_string(),
            description: "Read back a large tool result that was stored as a reference.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 5000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return Ok(ToolResult::error("missing required argument: id"));
        }
        Ok(ToolResult::ok(self.store.read(id)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_truncates_cjk_blob_at_char_boundary() {
        let dir = std::env::temp_dir().join(format!(
            "blobs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        BlobStore::set_test_dir(&dir);
        let store = BlobStore::from_env();
        // 中文 blob 超 256KB：旧实现按字节切片在多字节字符内部 panic
        let big = "中文引用内容测试".repeat(40_000); // 8 chars × 3 bytes × 40000 ≈ 960KB
        let reference = store.spill(&big).unwrap();
        let text = store.read(&reference.id).unwrap();
        assert!(text.len() < MAX_READ + 200, "{}", text.len());
        assert!(text.contains("bytes shown"), "{}", &text[text.len().saturating_sub(120)..]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn blob_dir_override_is_used_verbatim() {
        let state = std::path::Path::new("/var/lib/agent-kit");
        assert_eq!(
            resolve_blob_dir(state, Some("/dev/shm/agent-kit-blobs")),
            std::path::PathBuf::from("/dev/shm/agent-kit-blobs")
        );
    }

    #[test]
    fn blob_dir_defaults_to_state_subdir() {
        let state = std::path::Path::new("/var/lib/agent-kit");
        assert_eq!(resolve_blob_dir(state, None), std::path::PathBuf::from("/var/lib/agent-kit/blobs"));
        assert_eq!(
            resolve_blob_dir(state, Some("   ")),
            std::path::PathBuf::from("/var/lib/agent-kit/blobs"),
            "blank override must fall back to the durable state dir"
        );
    }
}
