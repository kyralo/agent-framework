//! Coding 工具包：git 三件套 + 代码搜索（《应用场景评估》建议 2）。
//!
//! - `git_status` / `git_diff` / `git_commit`:只读两件 + 提交(写,需审批)
//! - `code_search`: 递归**子串**搜索(限工作区,零依赖——逐文件逐行;跳过符号链接
//!   与超大文件,防外读与链接环)
//!
//! 与文件三件套同享工作区白名单（manifest `[sandbox.config] workdir` / `AGENT_KIT_WORKDIR`）与 RBAC 治理。

use serde_json::{json, Value};
use std::sync::Arc;

use crate::contracts::{CallCtx, Sandbox, SideEffect, Tool, ToolResult, ToolSpec};
use crate::engine::files::Workspace;
use crate::error::{AgentError, Result};

/// POSIX 单引号转义:模型可控的参数(git commit -m、ref)进 `sh -c` 前必须引用,
/// 否则参数内容就是任意 shell 注入。
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// code_search 单文件大小上限:生成物/混合文本逐行扫没有价值,还可能拖垮 15s 预算。
const MAX_SEARCH_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// code_search 遍历条目上限:防御异常庞大的目录树(正常代码库远小于此)。
const MAX_SCAN_ENTRIES: usize = 100_000;
/// git 直连输出的内存上限（与 coding_output 的 32KB 封顶一致）。
const OUTPUT_CAP: usize = 32 * 1024;

/// coding 工具的命令执行入口:`sandbox` 为 Some（清单 `sandbox.builtin = "local"` 或
/// 已连接沙箱扩展）时命令经 `Sandbox::exec`（工作区 cd + 沙箱超时/输出上限）；
/// None（deny 或未配沙箱）时直接执行（现状行为,RBAC/审批管控）。
/// 文件三件套与 code_search 不经此处:前者是 fs 操作(路径约束即边界),后者不执行命令。
#[derive(Clone)]
pub struct CodingExec {
    sandbox: Option<Arc<dyn Sandbox>>,
    ws: Workspace,
}

impl CodingExec {
    pub fn new(sandbox: Option<Arc<dyn Sandbox>>, ws: Workspace) -> Self {
        CodingExec { sandbox, ws }
    }

    pub fn git(&self, args: &[&str]) -> Result<String> {
        let quoted = args.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ");
        // 工作区路径同样进 shell:含引号/$/反引号的 AGENT_KIT_WORKDIR 也是注入向量
        let cmd = format!("cd {} && git {}", sh_quote(&self.ws.root.to_string_lossy()), quoted);
        match &self.sandbox {
            Some(sb) => {
                let out = sb.exec(&cmd).map_err(|e| AgentError::Tool(e.to_string()))?;
                coding_output(&out.stdout, &out.stderr, out.exit_code, args, false)
            }
            None => {
                // 直连路径：两条输出管并发有界排水（防 >管道容量死锁 + 内存封顶），
                // 再 wait 收割退出码。
                let mut child = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&self.ws.root)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .map_err(|e| AgentError::Tool(format!("cannot run git: {e}")))?;
                let out_t = child.stdout.take().map(spawn_drain);
                let err_t = child.stderr.take().map(spawn_drain);
                let status = child
                    .wait()
                    .map_err(|e| AgentError::Tool(format!("git wait failed: {e}")))?;
                let (stdout, out_full) = join_drain(out_t);
                let (stderr, _) = join_drain(err_t);
                coding_output(&stdout, &stderr, status.code().unwrap_or(-1), args, out_full)
            }
        }
    }
}

fn coding_output(stdout: &str, stderr: &str, exit_code: i32, args: &[&str], already_truncated: bool) -> Result<String> {
    if exit_code != 0 {
        return Err(AgentError::Tool(format!("git {:?} failed: {}", args, stderr.trim())));
    }
    let mut text = stdout.to_string();
    if !stderr.trim().is_empty() {
        text.push_str(&format!("\n[stderr] {stderr}"));
    }
    // already_truncated：直连路径有界排水已丢弃超出部分；沙箱路径输出 ≤64KB，
    // 仍按 32KB 再封顶。truncate_utf8 保证字符边界（中文 diff 不 panic）。
    if text.len() > 32 * 1024 || already_truncated {
        text = crate::engine::truncate_utf8(&text, 32 * 1024);
        text.push_str("\n[output truncated at 32KB]");
    }
    Ok(text)
}

/// git 直连路径的有界排水线程：保留前 OUTPUT_CAP 字节，其余读出丢弃。
/// 必须先起排水线程再 wait——否则输出超管道容量会互等死锁（与沙箱同一教训）。
fn spawn_drain<R: std::io::Read + Send + 'static>(mut stream: R) -> std::thread::JoinHandle<(String, bool)> {
    std::thread::spawn(move || {
        crate::engine::read_bounded(&mut stream, OUTPUT_CAP).unwrap_or((String::new(), false))
    })
}

fn join_drain(handle: Option<std::thread::JoinHandle<(String, bool)>>) -> (String, bool) {
    handle.and_then(|h| h.join().ok()).unwrap_or((String::new(), false))
}

pub struct GitStatus {
    pub exec: Arc<CodingExec>,
}

impl GitStatus {
    pub fn new(exec: Arc<CodingExec>) -> Self {
        GitStatus { exec }
    }
}

impl Tool for GitStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_status".into(),
            description: "Show git working tree status (porcelain + branch). Read-only.".into(),
            parameters: json!({"type":"object","properties":{}}),
            side_effect: SideEffect::Read,
            timeout_ms: 10_000,
        }
    }
    fn invoke(&self, _c: &CallCtx, _a: &Value) -> Result<ToolResult> {
        match self.exec.git(&["status", "--short", "--branch"]) {
            Ok(t) => Ok(ToolResult::ok(t)),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

pub struct GitDiff {
    pub exec: Arc<CodingExec>,
}

impl GitDiff {
    pub fn new(exec: Arc<CodingExec>) -> Self {
        GitDiff { exec }
    }
}

impl Tool for GitDiff {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_diff".into(),
            description: "Show git diff (working tree by default; pass staged=true for --cached, ref=<ref> to compare). Read-only.".into(),
            parameters: json!({"type":"object","properties":{
                "staged":{"type":"boolean","description":"diff --cached"},
                "ref":{"type":"string","description":"compare against a ref (e.g. HEAD~1)"}}}),
            side_effect: SideEffect::Read,
            timeout_ms: 10_000,
        }
    }
    fn invoke(&self, _c: &CallCtx, args: &Value) -> Result<ToolResult> {
        let mut cmd = vec!["diff", "--stat", "-p"];
        if args.get("staged").and_then(Value::as_bool).unwrap_or(false) {
            cmd.push("--cached");
        }
        if let Some(r) = args.get("ref").and_then(Value::as_str) {
            // git 选项注入防御：`--output=<path>` 之类以 '-' 开头的参数会把 diff
            // 写到任意路径——绕过工作区约束，且本工具是 Read 副作用（不经审批）。
            if r.starts_with('-') {
                return Ok(ToolResult::error(format!(
                    "invalid ref '{r}': must not start with '-'"
                )));
            }
            cmd.push(r);
        }
        match self.exec.git(&cmd) {
            Ok(t) => Ok(ToolResult::ok(t)),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

pub struct GitCommit {
    pub exec: Arc<CodingExec>,
}

impl GitCommit {
    pub fn new(exec: Arc<CodingExec>) -> Self {
        GitCommit { exec }
    }
}

impl Tool for GitCommit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_commit".into(),
            description: "Stage all changes (git add -A) and create a commit. Write operation — requires approval.".into(),
            parameters: json!({"type":"object","properties":{
                "message":{"type":"string","description":"commit message"}},"required":["message"]}),
            side_effect: SideEffect::Write,
            timeout_ms: 30_000,
        }
    }
    fn invoke(&self, _c: &CallCtx, args: &Value) -> Result<ToolResult> {
        let msg = args.get("message").and_then(Value::as_str).unwrap_or("");
        if msg.trim().is_empty() {
            return Ok(ToolResult::error("message must not be empty"));
        }
        match (self.exec.git(&["add", "-A"]), self.exec.git(&["commit", "-m", msg])) {
            (Ok(_), Ok(out)) => Ok(ToolResult::ok(out)),
            (_, Err(e)) | (Err(e), _) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

// ---------------------------------------------------------------- 代码搜索

pub struct CodeSearch {
    pub(crate) ws: Workspace,
}

impl CodeSearch {
    pub fn new(ws: Workspace) -> Self {
        CodeSearch { ws }
    }
}

impl Tool for CodeSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "code_search".into(),
            description: "Search file contents under the workspace for a substring (case-insensitive). Returns file:line: text matches. Use path_filter to narrow by substring of path.".into(),
            parameters: json!({"type":"object","properties":{
                "query":{"type":"string","description":"substring to find"},
                "path_filter":{"type":"string","description":"only search paths containing this substring"},
                "max_results":{"type":"integer","description":"default 50"}},"required":["query"]}),
            side_effect: SideEffect::Read,
            timeout_ms: 15_000,
        }
    }
    fn invoke(&self, _c: &CallCtx, args: &Value) -> Result<ToolResult> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("").to_lowercase();
        if query.is_empty() {
            return Ok(ToolResult::error("query must not be empty"));
        }
        let path_filter = args.get("path_filter").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let max = args.get("max_results").and_then(Value::as_u64).unwrap_or(50) as usize;

        let root = self.ws.root.clone();
        let mut hits = vec![];
        let mut stack = vec![root.clone()];
        let mut scanned = 0usize;
        let skip = |p: &std::path::Path| {
            p.file_name()
                .map(|n| {
                    n == ".git"
                        || n == "target"
                        || n == "node_modules"
                        || n == ".venv"
                        || n == "venv"
                        || n == "dist"
                        || n == "build"
                        || n == "__pycache__"
                        || n == ".agent-kit-state"
                })
                .unwrap_or(false)
        };
        let ascii_query = query.is_ascii();
        let q_bytes = query.as_bytes();
        let contains_query = |line: &str| -> bool {
            if ascii_query {
                let lb = line.as_bytes();
                if q_bytes.len() > lb.len() {
                    return false;
                }
                lb.windows(q_bytes.len())
                    .any(|w| w.eq_ignore_ascii_case(q_bytes))
            } else {
                line.to_lowercase().contains(&query)
            }
        };
        'outer: while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                scanned += 1;
                if scanned > MAX_SCAN_ENTRIES {
                    break 'outer; // 异常庞大的目录树：返回已有结果而非扫到超时
                }
                let p = e.path();
                if skip(&p) { continue; }
                // 符号链接一律跳过（DirEntry::file_type 不跟随）：跟随链接会读出
                // 工作区外的内容，目录链接环还会无限遍历。
                if e.file_type().map(|t| t.is_symlink()).unwrap_or(true) { continue; }
                if p.is_dir() {
                    stack.push(p);
                } else {
                    // 超大文件（生成物/混合文本）逐行扫没有价值还拖垮 15s 预算——跳过。
                    if e.metadata().map(|m| m.len() > MAX_SEARCH_FILE_BYTES).unwrap_or(true) { continue; }
                    let rel = p.strip_prefix(&root).unwrap_or(&p).to_string_lossy().to_lowercase();
                    if !path_filter.is_empty() && !rel.contains(&path_filter) { continue; }
                    let Ok(text) = std::fs::read_to_string(&p) else { continue };
                    for (i, line) in text.lines().enumerate() {
                        if contains_query(line) {
                            hits.push(format!("{}:{}: {}", p.strip_prefix(&root).unwrap_or(&p).display(), i + 1, line.trim()));
                            if hits.len() >= max { break; }
                        }
                    }
                }
                if hits.len() >= max { break 'outer; }
            }
        }
        if hits.is_empty() {
            Ok(ToolResult::ok(format!("no matches for '{query}'")))
        } else {
            Ok(ToolResult::ok(hits.join("\n")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> CallCtx {
        CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] }
    }

    #[test]
    fn code_search_finds_matches_and_respects_filter() {
        let dir = std::env::temp_dir().join(format!("cs-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn hello() {}\n// FINDME here\n").unwrap();
        std::fs::write(dir.join("doc.md"), "FINDME in docs\n").unwrap();
        std::env::set_var("AGENT_KIT_WORKDIR", &dir);

        let t = CodeSearch { ws: Workspace::resolve(None) };
        let all = t.invoke(&ctx(), &json!({"query": "findme"})).unwrap();
        assert!(all.content.contains("src/a.rs:2"), "{}", all.content);
        assert!(all.content.contains("doc.md:1"));

        let filtered = t.invoke(&ctx(), &json!({"query": "findme", "path_filter": ".rs"})).unwrap();
        assert!(filtered.content.contains("a.rs"));
        assert!(!filtered.content.contains("doc.md"), "path_filter 应排除 md: {}", filtered.content);

        let none = t.invoke(&ctx(), &json!({"query": "zzz_not_there"})).unwrap();
        assert!(none.content.contains("no matches"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn git_diff_rejects_option_injection_via_ref() {
        // `--output=<path>` 是 git 自身选项：会把 diff 写到任意路径（Read 副作用、
        // 不经审批、绕过工作区）。以 '-' 开头的 ref 一律拒绝。
        let dir = std::env::temp_dir().join(format!("gd-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = GitDiff { exec: Arc::new(CodingExec::new(None, Workspace::from_dir(&dir))) };
        let r = tool.invoke(&ctx(), &json!({"ref": "--output=/tmp/akit-gitdiff-pwn"})).unwrap();
        assert!(r.is_error, "{}", r.content);
        assert!(r.content.contains("must not start with '-'"), "{}", r.content);
        assert!(!std::path::Path::new("/tmp/akit-gitdiff-pwn").exists(), "注入的输出文件不得被创建");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn code_search_skips_symlinks_and_dangling_link_dirs() {
        let base = std::env::temp_dir().join(format!("cs-link-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("src/a.rs"), "SECRET_TOKEN_XYZ inside\n").unwrap();
        // 指向工作区外的文件链接与目录链接（目录链接里也有同 token 文件）
        std::fs::write(outside.join("leaked.txt"), "SECRET_TOKEN_XYZ outside\n").unwrap();
        std::os::unix::fs::symlink(outside.join("leaked.txt"), ws.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("linkdir")).unwrap();
        // 悬空目录链接自指成环——跟随会无限遍历
        std::os::unix::fs::symlink("..", ws.join("loopdir")).unwrap();

        let t = CodeSearch { ws: Workspace::from_dir(&ws) };
        let r = t.invoke(&ctx(), &json!({"query": "SECRET_TOKEN_XYZ"})).unwrap();
        assert!(r.content.contains("src/a.rs"), "工作区内文件应命中: {}", r.content);
        assert!(!r.content.contains("leaked"), "不得读出链接目标: {}", r.content);
        assert!(!r.content.contains("outside"), "不得经目录链接外读: {}", r.content);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn coding_output_truncates_cjk_at_char_boundary() {
        // 中文 diff 输出超 32KB：旧实现 String::truncate 在字符内部 panic
        let big = "中文diff输出内容".repeat(3000); // 3000 * 8 chars * 3 bytes ≈ 72KB
        let out = coding_output(&big, "", 0, &["diff"], false).unwrap();
        assert!(out.len() < 33 * 1024, "截断后应封顶: {}", out.len());
        assert!(out.contains("[output truncated at 32KB]"));
    }
}
