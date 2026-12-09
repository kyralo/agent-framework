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

pub mod audit;
pub mod blobs;
pub mod circuit;
pub mod channels;
pub mod coding;
pub mod control;
pub mod events;
pub mod exec;
pub mod experience;
pub mod files;
pub mod guard;
pub mod guardrails;
pub mod registry;
pub mod mcp;
mod mcp_http;
pub mod memory;
pub mod metrics;
pub mod remote;
pub mod retrieval;
pub mod run_loop;
pub mod schema;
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

/// 按**字节**上限截断，回落到 UTF-8 字符边界——`String::truncate` 与字节切片在
/// 多字节字符内部会 panic（中文内容 + 64KB/32KB/256KB 输出上限即触发）。
/// 返回值长度 ≤ max_bytes；用于工具输出/沙箱输出/blob 读取的封顶。
pub(crate) fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s[..cut].to_string()
}

/// 有界读取：最多保留 `cap` 字节，其余照常读出并**丢弃**（必须继续排水到 EOF，
/// 否则写端会阻塞在管道上——只停读不停排才是既封内存又不死锁的正确姿势）。
/// 返回 (保留内容（按字符边界截断）, 是否发生了丢弃)。
pub(crate) fn read_bounded<R: std::io::Read>(stream: &mut R, cap: usize) -> std::io::Result<(String, bool)> {
    let mut buf: Vec<u8> = Vec::with_capacity(cap.min(1 << 20));
    let mut chunk = [0u8; 8192];
    let mut discarded = false;
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if buf.len() < cap {
            let take = (cap - buf.len()).min(n);
            buf.extend_from_slice(&chunk[..take]);
            if take < n {
                discarded = true;
            }
        } else {
            discarded = true;
        }
    }
    Ok((truncate_utf8(&String::from_utf8_lossy(&buf), cap), discarded))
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
    use super::{preview, read_bounded, truncate_utf8};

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

    #[test]
    fn truncate_utf8_never_panics_and_caps_bytes() {
        // ASCII：等同直接截断
        assert_eq!(truncate_utf8("abcdef", 3), "abc");
        assert_eq!(truncate_utf8("abc", 3), "abc");
        assert_eq!(truncate_utf8("", 10), "");

        // 中文 + 上限落在字符内部：回落到边界而非 panic（3 字节/字）
        let s = "中文内容越界截断测试".repeat(100);
        let out = truncate_utf8(&s, 64 * 1024);
        assert!(out.len() <= 64 * 1024);
        assert!(s.starts_with(&out), "截断必须是前缀");
        assert!(out.is_char_boundary(out.len()));

        // 上限恰好落在 3 字节字符中间（64*1024 % 3 != 0）
        let three = "字".repeat(64 * 1024 / 3 + 2);
        let out2 = truncate_utf8(&three, 64 * 1024);
        assert!(out2.len() <= 64 * 1024 && out2.is_char_boundary(out2.len()));
        assert!(three.starts_with(&out2));
    }

    #[test]
    fn read_bounded_caps_and_keeps_draining_to_eof() {
        // 超上限：保留前 cap 字节、丢弃其余（丢弃标志置位）
        let big = vec![b'x'; 100_000];
        let (out, discarded) = read_bounded(&mut std::io::Cursor::new(big), 4096).unwrap();
        assert_eq!(out.len(), 4096);
        assert!(discarded);

        // 小于上限：完整保留、无丢弃
        let (out, discarded) = read_bounded(&mut std::io::Cursor::new("hello".as_bytes().to_vec()), 4096).unwrap();
        assert_eq!(out, "hello");
        assert!(!discarded);

        // 空流
        let (out, discarded) = read_bounded(&mut std::io::Cursor::new(Vec::new()), 4096).unwrap();
        assert!(out.is_empty() && !discarded);
    }
}
