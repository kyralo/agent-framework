use crate::error::Result;

#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

/// 隔离执行环境：代码与命令只能经由它运行。
pub trait Sandbox: Send + Sync {
    fn exec(&self, command: &str) -> Result<ExecOutput>;
}
