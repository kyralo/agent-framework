//! Coding 工具包：git 三件套 + 代码搜索（《应用场景评估》建议 2）。
//!
//! - `git_status` / `git_diff` / `git_commit`:只读两件 + 提交(写,需审批)
//! - `code_search`: 递归正则搜索(限工作区,零依赖——逐文件逐行子串/简易通配)
//!
//! 与文件三件套同享 `AGENT_KIT_WORKDIR` 白名单与 RBAC 治理。

use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

fn workdir() -> std::path::PathBuf {
    std::env::var("AGENT_KIT_WORKDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default())
}

/// 执行 git 命令(限工作区,输出截断)。
fn git(args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(workdir())
        .output()
        .map_err(|e| AgentError::Tool(format!("cannot run git: {e}")))?;
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(AgentError::Tool(format!("git {:?} failed: {}", args, err.trim())));
    }
    if !err_is_empty(&out.stderr) {
        text.push_str(&format!("\n[stderr] {}", String::from_utf8_lossy(&out.stderr)));
    }
    if text.len() > 32 * 1024 {
        text.truncate(32 * 1024);
        text.push_str("\n[output truncated at 32KB]");
    }
    Ok(text)
}

fn err_is_empty(b: &[u8]) -> bool {
    std::str::from_utf8(b).map(|s| s.trim().is_empty()).unwrap_or(true)
}

pub struct GitStatus;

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
        match git(&["status", "--short", "--branch"]) {
            Ok(t) => Ok(ToolResult::ok(t)),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

pub struct GitDiff;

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
            cmd.push(r);
        }
        match git(&cmd) {
            Ok(t) => Ok(ToolResult::ok(t)),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

pub struct GitCommit;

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
        match (git(&["add", "-A"]), git(&["commit", "-m", msg])) {
            (Ok(_), Ok(out)) => Ok(ToolResult::ok(out)),
            (_, Err(e)) | (Err(e), _) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

// ---------------------------------------------------------------- 代码搜索

pub struct CodeSearch;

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

        let root = workdir();
        let mut hits = vec![];
        let mut stack = vec![root.clone()];
        let skip = |p: &std::path::Path| {
            p.file_name().map(|n| n == ".git" || n == "target" || n == "node_modules").unwrap_or(false)
        };
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                let p = e.path();
                if skip(&p) { continue; }
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(&root).unwrap_or(&p).to_string_lossy().to_lowercase();
                    if !path_filter.is_empty() && !rel.contains(&path_filter) { continue; }
                    let Ok(text) = std::fs::read_to_string(&p) else { continue };
                    for (i, line) in text.lines().enumerate() {
                        if line.to_lowercase().contains(&query) {
                            hits.push(format!("{}:{}: {}", p.strip_prefix(&root).unwrap_or(&p).display(), i + 1, line.trim()));
                            if hits.len() >= max { break; }
                        }
                    }
                }
                if hits.len() >= max { break; }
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

        let t = CodeSearch;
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
}
