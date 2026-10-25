use std::io::{IsTerminal, BufRead, Write};

use crate::contracts::{Approval, ApprovalRequest, EventSource, Frontend};

/// 事件以 JSON 行写到 stderr；非交互，审批一律拒绝（测试与脚本用）。
pub struct CliFrontend;

impl Frontend for CliFrontend {
    fn name(&self) -> &str {
        "cli"
    }

    fn attach(&self, source: &dyn EventSource) {
        source.subscribe(Box::new(|e| {
            eprintln!("[event] {}", serde_json::to_string(e).unwrap_or_default());
        }));
    }

    fn approve(&self, req: &ApprovalRequest) -> Approval {
        eprintln!("[approval] denied (non-interactive): run {} tool {}: {}", req.run_id, req.tool, req.reason);
        Approval::Denied
    }
}

/// 终端交互审批（内置名 `prompt`）：在 stdin/stdout 上问 y/n。
/// stdin 不是终端（管道、脚本、测试）时直接拒绝，不会卡住等待输入。
pub struct PromptFrontend;

impl Frontend for PromptFrontend {
    fn name(&self) -> &str {
        "prompt"
    }

    fn attach(&self, source: &dyn EventSource) {
        source.subscribe(Box::new(|e| {
            eprintln!("[event] {}", serde_json::to_string(e).unwrap_or_default());
        }));
    }

    fn approve(&self, req: &ApprovalRequest) -> Approval {
        if !std::io::stdin().is_terminal() {
            eprintln!("[approval] denied (stdin is not a terminal): run {} tool {}", req.run_id, req.tool);
            return Approval::Denied;
        }
        print!("[approval] tool '{}' wants to run: {}. Approve? [y/N] ", req.tool, req.reason);
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        match std::io::stdin().lock().read_line(&mut answer) {
            Ok(0) => Approval::Denied, // EOF
            Ok(_) if answer.trim().eq_ignore_ascii_case("y") || answer.trim().eq_ignore_ascii_case("yes") => Approval::Granted,
            Ok(_) => Approval::Denied,
            Err(_) => Approval::Denied,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_denies_when_stdin_is_not_a_terminal() {
        // cargo test 的 stdin 不是终端
        let a = PromptFrontend.approve(&ApprovalRequest {
            run_id: "r".into(),
            tool: "t".into(),
            reason: "wants to write".into(),
        });
        assert!(matches!(a, Approval::Denied));
    }

    #[test]
    fn cli_always_denies() {
        let a = CliFrontend.approve(&ApprovalRequest { run_id: "r".into(), tool: "t".into(), reason: "x".into() });
        assert!(matches!(a, Approval::Denied));
    }
}
