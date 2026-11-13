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
pub mod channels;
pub mod coding;
pub mod events;
pub mod exec;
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

/// 按**字符**截断，用于 hook 载荷 / 日志预览。
///
/// 不能直接用 `&s[..n]`：那按字节切片，n 落在多字节 UTF-8 字符内部时会 panic
/// （中文内容极易触发，且 panic 会打掉整个基座进程）。
pub(crate) fn preview(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

/// 结构化日志行（合法 JSON：字段间逗号、key/value 冒号——旧实现手工拼接曾产出坏 JSON）。
pub fn structured_log_line(ts: u128, level: &str, msg: &str) -> String {
    serde_json::json!({ "ts": ts, "level": level, "msg": msg }).to_string()
}

/// 引擎日志出口:AGENT_KIT_LOG_FORMAT=json 时输出 JSON 行,否则纯文本。
#[macro_export]
macro_rules! elog {
    ($($arg:tt)*) => {
        if std::env::var("AGENT_KIT_LOG_FORMAT").map(|v| v == "json").unwrap_or(false) {
            let msg = format!($($arg)*);
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis()).unwrap_or(0);
            eprintln!("{}", $crate::engine::structured_log_line(ts, "info", &msg));
        } else {
            eprintln!($($arg)*);
        }
    };
}

#[cfg(test)]
mod tests {
    use super::preview;

    #[test]
    fn preview_ascii() {
        assert_eq!(preview("abcdef", 3), "abc");
        assert_eq!(preview("abc", 3), "abc");
        assert_eq!(preview("", 3), "");
    }

    #[test]
    fn preview_cjk_never_panics() {
        // 2 字节 ASCII 前缀 + 中文：字符边界在 2+3k，字节 120 落在字符内部
        let s = format!("ab{}", "中文响应内容测试越界".repeat(20));
        let out = preview(&s, 120);
        assert_eq!(out.chars().count(), 120);
        assert!(out.starts_with("ab中文"));

        // 纯中文：同样按字符截断
        let cn = "中文响应内容测试越界切片".repeat(20);
        assert_eq!(preview(&cn, 120).chars().count(), 120);
    }

    #[test]
    fn preview_short_cjk_unchanged() {
        assert_eq!(preview("重启应用服务", 120), "重启应用服务");
    }
}
