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

fn cap_output(text: String) -> String {
    if text.len() > MAX_OUTPUT {
        // 字节上限截断回落到 UTF-8 字符边界——`String::truncate` 在多字节字符
        // 内部会 panic（中文输出 + 64KB 上限即触发）。
        let mut out = crate::engine::truncate_utf8(&text, MAX_OUTPUT);
        out.push_str(&format!("\n[output truncated at {MAX_OUTPUT} bytes]"));
        return out;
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
        // 两条输出管**并发有界排水**：读满上限后继续读但丢弃——既封内存上限，又保持
        // 排水到 EOF（写端不会阻塞在管道上）。历史缺陷两连：先是不读导致 >64KB 输出
        // 死锁到超时强杀，后是无界 read_to_end（GB 级输出可 OOM）。
        let stdout_reader = child.stdout.take().map(drain_bounded);
        let stderr_reader = child.stderr.take().map(drain_bounded);
        let deadline = Instant::now() + self.timeout;
        loop {
            match child.try_wait().map_err(|e| AgentError::Sandbox(format!("wait failed: {e}")))? {
                Some(status) => {
                    let (mut stdout, out_full) = join_reader(stdout_reader);
                    let (mut stderr, err_full) = join_reader(stderr_reader);
                    if out_full {
                        stdout.push_str(&format!("\n[output truncated at {MAX_OUTPUT} bytes]"));
                    }
                    if err_full {
                        stderr.push_str(&format!("\n[output truncated at {MAX_OUTPUT} bytes]"));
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
                        // 不 join 排水管（写端可能被残留孙进程持有）——detached 即可，
                        // 进程退出时统一回收；错误信息保持可诊断的原语义。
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

/// 后台线程有界排水：保留前 MAX_OUTPUT 字节，其余读出后丢弃（保持排水到 EOF）。
fn drain_bounded<R: std::io::Read + Send + 'static>(
    mut stream: R,
) -> std::thread::JoinHandle<(String, bool)> {
    std::thread::spawn(move || {
        crate::engine::read_bounded(&mut stream, MAX_OUTPUT).unwrap_or((String::new(), false))
    })
}

fn join_reader(handle: Option<std::thread::JoinHandle<(String, bool)>>) -> (String, bool) {
    handle.and_then(|h| h.join().ok()).unwrap_or((String::new(), false))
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

    #[test]
    fn local_truncates_cjk_output_at_char_boundary() {
        // 中文输出超 64KB：旧实现 String::truncate 在多字节字符内部 panic
        let sb = LocalSandbox::new(Duration::from_secs(10));
        let out = sb.exec("yes 中文 | head -c 70000").unwrap();
        assert!(out.stdout.len() < MAX_OUTPUT + 100, "{}", out.stdout.len());
        assert!(out.stdout.contains("truncated"), "{}", &out.stdout[out.stdout.len().saturating_sub(100)..]);
        // 截断点落在字符边界（非法 UTF-8 前缀不存在——String 本身保证，这里验证未 panic）
        assert!(out.stdout.is_char_boundary(out.stdout.len()));
    }
}
