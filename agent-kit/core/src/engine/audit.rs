//! 审计日志：治理相关事件的 JSONL 落盘（可选，`AGENT_KIT_AUDIT_LOG` 指向文件时启用）。
//!
//! 与事件流持久化（events 表，服务于回放/归因）不同：审计日志面向**合规留痕**——
//! 只记录运行生命周期与工具调用类事件，每行带写入时刻的 Unix 毫秒时间戳；
//! 文件按大小滚动（`AGENT_KIT_AUDIT_MAX_BYTES`，超限改名 `<path>.1` 后重建）。

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::Value;

/// 进入审计日志的事件类型（运行生命周期 + 工具调用）。
const AUDITED: &[&str] = &[
    "run_started",
    "delegate_started",
    "tool_started",
    "tool_finished",
    "run_suspended",
    "run_resumed",
    "run_finished",
    "run_failed",
];

struct AuditFile {
    file: Option<std::fs::File>,
    written_bytes: u64,
}

pub struct AuditLog {
    path: PathBuf,
    max_bytes: u64,
    state: Mutex<AuditFile>,
    /// 写失败计数（打开/写入任一环节）；首次失败发一次 WARNING。
    /// 审计缺失必须可见——静默失败曾让"看起来开了却没写"。
    write_failures: std::sync::atomic::AtomicU64,
    warned: std::sync::atomic::AtomicBool,
}

impl AuditLog {
    /// `AGENT_KIT_AUDIT_LOG` 未设置或为空 → None（审计关闭）。
    /// `AGENT_KIT_AUDIT_MAX_BYTES` 单文件上限（缺省 16 MiB，超限滚动到 `.1`）。
    pub fn from_env() -> Option<AuditLog> {
        let path = std::env::var("AGENT_KIT_AUDIT_LOG").ok()?;
        if path.trim().is_empty() {
            return None;
        }
        let max_bytes = std::env::var("AGENT_KIT_AUDIT_MAX_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(16 * 1024 * 1024);
        Some(AuditLog {
            path: PathBuf::from(path),
            max_bytes,
            state: Mutex::new(AuditFile { file: None, written_bytes: 0 }),
            write_failures: std::sync::atomic::AtomicU64::new(0),
            warned: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// 供 EventBus 订阅端在序列化之前过滤非治理事件（如高频 `LlmDelta`），避免无用 JSON 分配。
    pub fn is_audited_event(event: &crate::contracts::Event) -> bool {
        use crate::contracts::Event;
        matches!(
            event,
            Event::RunStarted { .. }
                | Event::DelegateStarted { .. }
                | Event::ToolStarted { .. }
                | Event::ToolFinished { .. }
                | Event::RunSuspended { .. }
                | Event::RunResumed { .. }
                | Event::RunFinished { .. }
                | Event::RunFailed { .. }
        )
    }

    /// 累计写失败次数（运维可观测；持续增长说明审计不可用，需检查磁盘/权限）。
    pub fn write_failures(&self) -> u64 {
        self.write_failures.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn note_failure(&self) {
        let n = self.write_failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if !self.warned.swap(true, std::sync::atomic::Ordering::Relaxed) || n.is_multiple_of(1000) {
            crate::elog!("[audit] WARNING: 审计写失败（累计 {} 次，path={}）——检查磁盘/权限", n + 1, self.path.display());
        }
    }

    /// 追加一行审计记录；非治理事件静默跳过。写失败不阻断运行（尽力而为）。
    pub fn record(&self, event: &Value) {
        let et = event.get("type").and_then(Value::as_str).unwrap_or("");
        if !AUDITED.contains(&et) {
            return;
        }
        #[derive(serde::Serialize)]
        struct AuditRow<'a> {
            ts: u64,
            event: &'a Value,
        }
        let Ok(mut line) = serde_json::to_string(&AuditRow { ts: now_ms(), event }) else { return };
        line.push('\n');

        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(_) => {
                self.note_failure();
                return;
            }
        };
        if guard.file.is_none() {
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::OpenOptions::new().create(true).append(true).open(&self.path) {
                Ok(f) => {
                    let existing_len = f.metadata().map(|m| m.len()).unwrap_or(0);
                    guard.written_bytes = existing_len;
                    guard.file = Some(f);
                }
                Err(_) => {
                    self.note_failure();
                    return;
                }
            }
        }
        // 内存跟踪已写字节数，避免每条审计事件触发一次 fs::metadata 系统调用。
        if guard.written_bytes > 0 && guard.written_bytes + line.len() as u64 > self.max_bytes {
            guard.file = None;
            guard.written_bytes = 0;
            let rotated = self.path.with_extension("1");
            let _ = std::fs::rename(&self.path, &rotated);
            match std::fs::OpenOptions::new().create(true).append(true).open(&self.path) {
                Ok(f) => guard.file = Some(f),
                Err(_) => {
                    self.note_failure();
                    return;
                }
            }
        }
        if let Some(f) = guard.file.as_mut() {
            if f.write_all(line.as_bytes()).is_err() {
                self.note_failure();
            } else {
                guard.written_bytes += line.len() as u64;
            }
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// env 变量是进程级的：审计相关断言全部持锁串行，结束时清理。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "audit-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn records_lifecycle_events_as_jsonl_and_skips_others() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = temp_dir("jsonl");
        let path = dir.join("audit.jsonl");
        std::env::set_var("AGENT_KIT_AUDIT_LOG", &path);
        std::env::remove_var("AGENT_KIT_AUDIT_MAX_BYTES");
        let audit = AuditLog::from_env().expect("env 已设置");
        audit.record(&json!({ "type": "tool_started", "run_id": "r-1", "name": "file_read" }));
        audit.record(&json!({ "type": "llm_delta", "run_id": "r-1", "text": "noise" }));
        audit.record(&json!({ "type": "run_finished", "run_id": "r-1" }));

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "llm_delta 不进审计: {text}");
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert!(first["ts"].is_u64(), "每行带时间戳");
        assert_eq!(first["event"]["type"], "tool_started");
        std::env::remove_var("AGENT_KIT_AUDIT_LOG");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rotates_when_file_exceeds_max_bytes() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = temp_dir("rotate");
        let path = dir.join("audit.jsonl");
        std::env::set_var("AGENT_KIT_AUDIT_LOG", &path);
        std::env::set_var("AGENT_KIT_AUDIT_MAX_BYTES", "1");
        let audit = AuditLog::from_env().unwrap();
        audit.record(&json!({ "type": "run_started", "run_id": "r-1" }));
        audit.record(&json!({ "type": "run_started", "run_id": "r-2" }));

        assert!(path.exists(), "滚动后新文件在原路径");
        assert!(dir.join("audit.1").exists(), "旧内容滚动到 .1");
        std::env::remove_var("AGENT_KIT_AUDIT_LOG");
        std::env::remove_var("AGENT_KIT_AUDIT_MAX_BYTES");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn creates_missing_parent_directories() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = temp_dir("nested");
        let path = dir.join("deep/nested/path/audit.jsonl");
        assert!(!path.parent().unwrap().exists());
        std::env::set_var("AGENT_KIT_AUDIT_LOG", &path);
        let audit = AuditLog::from_env().unwrap();
        audit.record(&json!({ "type": "run_started", "run_id": "r-1" }));
        assert!(path.exists(), "父目录自动创建后审计必须可写");
        std::env::remove_var("AGENT_KIT_AUDIT_LOG");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn write_failures_are_counted_not_silent() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = temp_dir("failpath");
        // 指向"文件"位置实际是目录 → open 必失败
        let bad = dir.join("is-a-dir");
        std::fs::create_dir_all(&bad).unwrap();
        std::env::set_var("AGENT_KIT_AUDIT_LOG", &bad);
        let audit = AuditLog::from_env().unwrap();
        audit.record(&json!({ "type": "run_started", "run_id": "r-1" }));
        audit.record(&json!({ "type": "run_finished", "run_id": "r-1" }));
        assert_eq!(audit.write_failures(), 2, "失败必须计数而非静默");
        std::env::remove_var("AGENT_KIT_AUDIT_LOG");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn disabled_when_env_unset_or_blank() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::remove_var("AGENT_KIT_AUDIT_LOG");
        assert!(AuditLog::from_env().is_none());
        std::env::set_var("AGENT_KIT_AUDIT_LOG", "  ");
        assert!(AuditLog::from_env().is_none());
        std::env::remove_var("AGENT_KIT_AUDIT_LOG");
    }
}
