use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::contracts::{ExecOutput, Sandbox};
use crate::error::{AgentError, Result};

/// 拒绝一切执行（默认内置）。在接入真正的容器沙箱之前，这是唯一安全的默认值。
pub struct DenySandbox;

impl Sandbox for DenySandbox {
    fn exec(&self, _command: &str) -> Result<ExecOutput> {
        Err(AgentError::Sandbox("no sandbox backend configured".to_string()))
    }
}

/// 单条输出（stdout/stderr 各计）的字符上限，超出截断并加标记。
const MAX_OUTPUT: usize = 64 * 1024;

/// 本机执行后端（内置名 `local`）：`sh -c <command>`，带超时与输出上限。
///
/// **这不是隔离沙箱**：没有文件系统、网络或权限隔离，仅供本机开发与测试
/// 跑可信命令；不可信代码必须接真正的沙箱扩展。默认内置仍是 `deny`。
/// 超时来自 `AGENT_KIT_SANDBOX_TIMEOUT_MS`，缺省 10000。
pub struct LocalSandbox {
    timeout: Duration,
}

impl LocalSandbox {
    pub fn new(timeout: Duration) -> Self {
        LocalSandbox { timeout: timeout.max(Duration::from_millis(50)) }
    }

    /// 从 `AGENT_KIT_SANDBOX_TIMEOUT_MS` 读超时，缺省 10 秒。
    pub fn from_env() -> Self {
        let ms = std::env::var("AGENT_KIT_SANDBOX_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10_000);
        Self::new(Duration::from_millis(ms))
    }
}

fn cap_output(mut text: String) -> String {
    if text.len() > MAX_OUTPUT {
        text.truncate(MAX_OUTPUT);
        text.push_str(&format!("\n[output truncated at {MAX_OUTPUT} chars]"));
    }
    text
}

impl Sandbox for LocalSandbox {
    fn exec(&self, command: &str) -> Result<ExecOutput> {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(command)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| AgentError::Sandbox(format!("cannot spawn: {e}")))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            match child.try_wait().map_err(|e| AgentError::Sandbox(format!("wait failed: {e}")))? {
                Some(status) => {
                    let mut stdout = String::new();
                    let mut stderr = String::new();
                    if let Some(mut s) = child.stdout.take() {
                        let _ = s.read_to_string(&mut stdout);
                    }
                    if let Some(mut s) = child.stderr.take() {
                        let _ = s.read_to_string(&mut stderr);
                    }
                    return Ok(ExecOutput {
                        stdout: cap_output(stdout),
                        stderr: cap_output(stderr),
                        exit_code: status.code().unwrap_or(-1),
                    });
                }
                None => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(AgentError::Sandbox(format!(
                            "command timed out after {} ms: {command}",
                            self.timeout.as_millis()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_rejects_everything() {
        assert!(DenySandbox.exec("echo hi").is_err());
    }

    #[test]
    fn local_runs_a_command_and_captures_output() {
        let sb = LocalSandbox::new(Duration::from_secs(5));
        let out = sb.exec("echo hello; echo oops >&2; exit 3").unwrap();
        assert_eq!(out.stdout.trim(), "hello");
        assert_eq!(out.stderr.trim(), "oops");
        assert_eq!(out.exit_code, 3);
    }

    #[test]
    fn local_kills_commands_that_exceed_the_timeout() {
        let sb = LocalSandbox::new(Duration::from_millis(100));
        let err = sb.exec("sleep 5").unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
    }
}
