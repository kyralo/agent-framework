//! Agent Engine：Rust 基座里只含"机制"的部分。
//!
//! | 子模块 | 职责 |
//! | --- | --- |
//! | [`transport`] | 帧编解码、握手与清单核对、请求路由、超时 |
//! | [`supervisor`] | 监听、口令、就绪信号、控制连接、退出与防孤儿 |
//! | [`registry`] | 清单解析与校验、槽位表、按清单装配与降级 |
//! | [`guard`] | 权限执行点、步数/深度/时限预算、工具白名单 |
//! | [`run_loop`] | 内循环状态机、子运行、挂起与恢复 |
//! | [`state`] | 运行状态、检查点、会话草稿区的持有 |
//!
//! 规则：引擎不含任何针对具体模型、工具、业务的分支；规则的内容来自清单或扩展，引擎只负责强制执行。

pub mod blobs;
pub mod circuit;
pub mod coding;
pub mod events;
pub mod experience;
pub mod files;
pub mod guard;
pub mod registry;
pub mod mcp;
pub mod memory;
pub mod metrics;
pub mod remote;
pub mod retrieval;
pub mod run_loop;
pub mod skills;
pub mod state;
pub mod team_notes;
pub mod supervisor;
pub mod todos;
pub mod tool_registry;
pub mod transport;

/// 引擎日志出口:AGENT_KIT_LOG_FORMAT=json 时输出 JSON 行,否则纯文本。
#[macro_export]
macro_rules! elog {
    ($($arg:tt)*) => {
        if std::env::var("AGENT_KIT_LOG_FORMAT").map(|v| v == "json").unwrap_or(false) {
            let msg = format!($($arg)*);
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis()).unwrap_or(0);
            eprintln!("{{\"ts\":{},\"level\":\"info\",\"msg\":{}}}", ts, serde_json::to_string(&msg).unwrap_or_default());
        } else {
            eprintln!($($arg)*);
        }
    };
}
