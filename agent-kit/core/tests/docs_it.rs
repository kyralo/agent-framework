//! 文档即契约的回归防线（FIX_PLAN"连续验证机制"的固化）：
//!
//! 1. 文档里出现的每个 `agent-kit <子命令>` 必须是二进制 usage 的子集——
//!    防止"文档教用户跑一条不存在的命令"（eval 曾整条命令文档声称 ✅ 而实现缺失）。
//! 2. 文档内的相对链接（.md/.svg/.png）目标必须存在——防止断链。
//!
//! 覆盖范围：agent-kit 根的 README / QUICKSTART / INTEGRATION 与 docs/ 全部 .md。
//! 根目录（仓库级）README 不在范围内——它属于外层项目。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

/// 从二进制 usage 提取子命令集合：运行无参数调用，解析 usage 文本里的
/// `agent-kit <word>` 行。
fn usage_subcommands() -> BTreeSet<String> {
    let bin = env!("CARGO_BIN_EXE_agent-kit");
    let out = Command::new(bin).output().expect("run agent-kit without args");
    let text = String::from_utf8_lossy(&out.stderr);
    let mut cmds = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("agent-kit ") {
            if let Some(word) = rest.split_whitespace().next() {
                if word.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
                    cmds.insert(word.to_string());
                }
            }
        }
    }
    assert!(cmds.contains("run"), "usage 解析异常: {text}");
    cmds
}

fn doc_files() -> Vec<PathBuf> {
    let mut out = vec![];
    for rel in ["README.md", "QUICKSTART.md", "INTEGRATION.md"] {
        out.push(Path::new(ROOT).join(rel));
    }
    // 仓库级 README（agent-kit 的上一级）：用户第一入口，也曾出现断链，
    // 之前不在覆盖范围内。
    let repo_root = Path::new(ROOT).parent().expect("repo root").join("README.md");
    if repo_root.exists() {
        out.push(repo_root);
    }
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).expect("read dir").flatten().collect();
        entries.sort_by_key(|e| e.path());
        for e in entries {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().map(|x| x == "md").unwrap_or(false) {
                out.push(p);
            }
        }
    }
    walk(&Path::new(ROOT).join("docs"), &mut out);
    out
}

/// 提取文中出现的 `agent-kit <word>`（跳过代码围栏不必要——命令只会在围栏或行内出现，都算承诺）。
fn referenced_commands(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut rest = text;
    while let Some(i) = rest.find("agent-kit ") {
        let after = &rest[i + "agent-kit ".len()..];
        let word: String = after.chars().take_while(|c| c.is_ascii_lowercase() || *c == '-').collect();
        if !word.is_empty() {
            found.insert(word);
        }
        rest = &rest[i + 1..];
    }
    found
}

/// 提取 markdown 相对链接目标（.md/.svg/.png），跳过代码围栏与网络/锚点链接。
fn referenced_links(text: &str) -> Vec<String> {
    let mut links = vec![];
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = line;
        while let Some(i) = rest.find("](") {
            let after = &rest[i + 2..];
            if let Some(j) = after.find(')') {
                let target = &after[..j];
                let base = target.split('#').next().unwrap_or("");
                if !base.is_empty()
                    && !base.starts_with("http://")
                    && !base.starts_with("https://")
                    && !base.starts_with("mailto:")
                    && (base.ends_with(".md") || base.ends_with(".svg") || base.ends_with(".png"))
                {
                    links.push(base.to_string());
                }
                rest = &after[j..];
            } else {
                rest = after;
            }
        }
    }
    links
}

#[test]
fn documented_cli_commands_exist_in_usage() {
    let usage_cmds = usage_subcommands();
    for file in doc_files() {
        let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        for cmd in referenced_commands(&text) {
            assert!(
                usage_cmds.contains(&cmd),
                "{} 引用了不存在的子命令 'agent-kit {}'（usage 只有 {:?}）——文档承诺必须与实现一致",
                file.display(),
                cmd,
                usage_cmds
            );
        }
    }
}

/// 事件数断言：文档里写 "N 种事件 / N 种结构化事件 / 事件（N 种）" 的 N
/// 必须与 contracts/events.rs 的 enum Event 变体数一致——防止事件增减后文档漂移。
#[test]
fn documented_event_count_matches_source() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/contracts/events.rs"))
        .expect("read events.rs");
    let body = src.split("pub enum Event {").nth(1).expect("enum Event missing");
    let body = body.split("\n}").next().expect("enum body");
    let mut count = 0usize;
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("///") || t.starts_with("//") || t.is_empty() {
            continue;
        }
        let first = t.split(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')).next().unwrap_or("");
        if !first.is_empty() && first.chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false) {
            count += 1;
        }
    }
    assert!(count >= 10, "events.rs 解析异常，变体数 {count}");

    for file in doc_files() {
        let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        for (li, line) in text.lines().enumerate() {
            if line.starts_with("```") {
                continue;
            }
            // 只认**事件数声明**的两种形态（其余数字——端口/测试数/上限/格式数——不受约束）：
            //   "N 种（结构化）事件"   数字后紧跟"种"，且其后 12 字符内出现"事件"
            //   "事件（N 种）"         数字前 8 字符内出现"事件（"
            let mut rest = line;
            while let Some(pos) = rest.find(|c: char| c.is_ascii_digit()) {
                let digits: String = rest[pos..].chars().take_while(|c| c.is_ascii_digit()).collect();
                let after = &rest[pos + digits.len()..];
                let before = &rest[..pos];
                let after_trim = after.trim_start();
                let is_event_count = (after_trim.starts_with("种")
                    && after_trim[..after_trim.len().min(12)].contains("事件"))
                    || before.ends_with("事件（");
                if is_event_count {
                    let n: usize = digits.parse().expect("digits");
                    assert_eq!(
                        n, count,
                        "{}:{} 声明 {} 种事件，但 events.rs 实际有 {} 个变体——事件增减必须同步文档",
                        file.display(),
                        li + 1,
                        n,
                        count
                    );
                }
                rest = after;
            }
        }
    }
}

#[test]
fn documented_relative_links_resolve() {
    for file in doc_files() {
        let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        for link in referenced_links(&text) {
            let target = file.parent().unwrap().join(&link);
            assert!(
                target.exists(),
                "{} 的链接 {} 无法解析（→ {}）",
                file.display(),
                link,
                target.display()
            );
        }
    }
}

// ---------------------------------------------------------------- 槽位表一致性

/// interfaces.md 的槽位总览表必须与 `slots::SLOTS` 一致：管线列 = wired 状态，
/// 内置实现列 = builtins 全集。防止文档单向漂移（permission/hooks 曾被写"未接通"）。
#[test]
fn interfaces_slot_table_matches_registry() {
    use agent_kit::slots;
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/reference/interfaces.md"))
        .expect("read interfaces.md");
    let mut checked = 0usize;
    for def in slots::SLOTS {
        let needle = format!("| {} | `{}` |", def.layer, def.name);
        let row = doc.lines().find(|l| l.contains(&needle))
            .unwrap_or_else(|| panic!("interfaces.md 缺少槽位 {} 的总览行", def.name));
        let cells: Vec<&str> = row.split('|').map(|c| c.trim()).collect();
        // cells: ["", layer, name, trait, 基数, 模式, builtins, 管线, ""]
        let builtins_cell = cells.get(6).unwrap_or_else(|| panic!("行格式异常: {row}"));
        for b in def.builtins {
            assert!(builtins_cell.contains(b), "槽位 {} 的内置实现列表缺 '{b}': {row}", def.name);
        }
        let pipeline_cell = cells.get(7).unwrap_or_else(|| panic!("行格式异常: {row}"));
        assert_eq!(
            pipeline_cell.contains("✅"),
            def.wired,
            "槽位 {} 的管线接通状态与 wired 不符: {row}",
            def.name
        );
        checked += 1;
    }
    assert!(checked >= 11, "应校验全部槽位,实际 {checked}");
}

/// interfaces.md 的每个槽位分节必须列出该槽位的全部内置实现（反引号包裹）——
/// 分节曾漏掉 layered/sqlite（总览表有测试锚定，分节此前没有）。
#[test]
fn interfaces_slot_sections_list_all_builtins() {
    use agent_kit::slots;
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/reference/interfaces.md"))
        .expect("read interfaces.md");
    let lines: Vec<&str> = doc.lines().collect();
    for def in slots::SLOTS {
        // 分节标题形如 "## capability.llm — `LlmProvider`"
        let header = format!("## {}.{} —", def.layer, def.name);
        let start = lines.iter().position(|l| l.starts_with(&header))
            .unwrap_or_else(|| panic!("interfaces.md 缺少分节 '{}'", header));
        let end = lines[start + 1..].iter().position(|l| l.starts_with("## ")).map(|i| start + 1 + i).unwrap_or(lines.len());
        let section = lines[start..end].join("\n");
        for b in def.builtins {
            assert!(
                section.contains(&format!("`{b}`")),
                "槽位 {} 的分节未列出内置实现 `{b}`",
                def.name
            );
        }
    }
}

/// interfaces.md 的"各语言 SDK 对照"表必须全部为 ✅——它曾整体滞后一个批次
/// （槽位接通后仍全标"未接通"）。新增行时漏标会在此挂测试。
#[test]
fn sdk_parity_table_fully_wired() {
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/reference/interfaces.md"))
        .expect("read interfaces.md");
    let table_start = doc.index_of("## 各语言 SDK 对照");
    let table_end = doc[table_start..]
        .find("Python（`sdk-python/agentkit/`")
        .map(|i| table_start + i)
        .expect("SDK 对照表未终止");
    let rows: Vec<&str> = doc[table_start..table_end]
        .lines()
        .filter(|l| l.starts_with("| `") || l.starts_with("| —"))
        .collect();
    assert!(rows.len() >= 11, "SDK 对照表应覆盖全部槽位,实际 {}: {rows:?}", rows.len());
    for row in rows {
        assert!(row.contains("✅"), "SDK 对照表存在未接通行: {row}");
    }
}

trait IndexOf {
    fn index_of(&self, needle: &str) -> usize;
}
impl IndexOf for str {
    fn index_of(&self, needle: &str) -> usize {
        self.find(needle).unwrap_or_else(|| panic!("missing {needle}"))
    }
}

/// 文档里出现的每个 `builtin = "x"` / `"builtin": "x"` 都必须是某个槽位声明过的
/// 内置实现名——MCP 那类"文档写了但 slots 没声明"的偏差由本测试兜住。
#[test]
fn documented_builtin_values_exist_in_slots() {
    use agent_kit::slots;
    let mut valid: BTreeSet<&str> = BTreeSet::new();
    for def in slots::SLOTS {
        for b in def.builtins {
            valid.insert(*b);
        }
    }
    for file in doc_files() {
        let text = std::fs::read_to_string(&file).expect("read doc");
        for line in text.lines() {
            let mut rest = line;
            while let Some(i) = rest.find("builtin") {
                let after = rest[i + "builtin".len()..].trim_start();
                // JSON 形态：``"builtin": "x"`` —— 先跳过 key 的收尾引号
                let after = after.strip_prefix('"').unwrap_or(after).trim_start();
                let Some(after) = after.strip_prefix(['=', ':']) else {
                    rest = &rest[i + 1..];
                    continue;
                };
                let after = after.trim_start();
                if let Some(stripped) = after.strip_prefix('"') {
                    if let Some(end) = stripped.find('"') {
                        let value = &stripped[..end];
                        if !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                            assert!(
                                value == "builtin" || valid.contains(value),
                                "{} 引用了未声明的 builtin '{value}'（已声明: {valid:?}）",
                                file.display()
                            );
                        }
                    }
                }
                rest = &rest[i + 1..];
            }
        }
    }
}

/// 文档中的"统一事件 / 类型（N 种）"清单行必须恰好枚举 events.rs 的全部变体名——
/// 历史缺陷：文档引用过不存在的 `team_note`、漏过 `eval_completed`/`delegate_started`。
/// 只校验数量（原断言）抓不住名字漂移，这里按名字集合校验。
#[test]
fn documented_event_name_lists_match_enum() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/contracts/events.rs"))
        .expect("read events.rs");
    let body = src.split("pub enum Event {").nth(1).expect("enum Event missing");
    let body = body.split("\n}").next().expect("enum body");
    let mut expected = BTreeSet::new();
    for line in body.lines() {
        let t = line.trim();
        if t.starts_with("///") || t.starts_with("//") || t.is_empty() {
            continue;
        }
        let name: String = t.chars().take_while(|c| c.is_ascii_uppercase() || c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_').collect();
        if name.chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false) {
            // serde rename_all = "snake_case"：小写驼峰转下划线
            let mut snake = String::new();
            for (i, c) in name.chars().enumerate() {
                if c.is_ascii_uppercase() {
                    if i > 0 {
                        snake.push('_');
                    }
                    snake.push(c.to_ascii_lowercase());
                } else {
                    snake.push(c);
                }
            }
            expected.insert(snake);
        }
    }
    assert!(expected.len() >= 10, "events.rs 解析异常: {expected:?}");

    let mut matched_lines = 0usize;
    for file in doc_files() {
        let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        for (li, line) in text.lines().enumerate() {
            if !line.contains("统一事件") && !line.contains("类型（15 种）") {
                continue;
            }
            matched_lines += 1;
            // 反引号段内按 '/' 再切（runbook 用 `a/b/c` 形式），取纯小写标识符片段
            let mut tokens = BTreeSet::new();
            for seg in line.split('`').skip(1).step_by(2) {
                for part in seg.split('/') {
                    let p = part.trim();
                    if !p.is_empty() && p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
                        tokens.insert(p.to_string());
                    }
                }
            }
            let missing: Vec<_> = expected.difference(&tokens).collect();
            assert!(
                missing.is_empty(),
                "{}:{} 事件清单缺少 {:?}——事件增减必须同步文档清单",
                file.display(),
                li + 1,
                missing
            );
            let extra: Vec<_> = tokens.difference(&expected).collect();
            // 允许清单行里的非事件名：`event`/`events`（帧类型字样）与事件通用字段
            // （`run_id`/`parent_run_id`/`session_id`/`profile`）——除此之外的名字
            // 必须是真实事件（曾抓到不存在的 `team_note`）。
            const ALLOWED: [&str; 6] = ["event", "events", "run_id", "parent_run_id", "session_id", "profile"];
            let unexpected: Vec<_> = extra.iter().filter(|t| !ALLOWED.contains(&t.as_str())).collect();
            assert!(
                unexpected.is_empty(),
                "{}:{} 引用了不存在的事件 {:?}——事件名必须与 events.rs 一致",
                file.display(),
                li + 1,
                unexpected
            );
        }
    }
    assert!(matched_lines >= 3, "事件清单行被删空（integration/runbook/protocol 应各有一行），仅匹配 {matched_lines} 行");
}

/// protocol.md 的控制连接方法表必须与 supervisor 的 dispatch 完全一致——
/// 历史缺陷：`status` 实现并暴露后文档方法表漏了它。
#[test]
fn control_methods_table_matches_supervisor() {
    let sup = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/engine/supervisor.rs"))
        .expect("read supervisor.rs");
    let mut methods = BTreeSet::new();
    let mut rest = sup.as_str();
    while let Some(i) = rest.find("(\"agent\", \"") {
        let after = &rest[i + "(\"agent\", \"".len()..];
        if let Some(end) = after.find('"') {
            methods.insert(after[..end].to_string());
        }
        rest = after;
    }
    assert!(methods.contains("run"), "dispatch 解析异常: {methods:?}");

    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/reference/protocol.md"))
        .expect("read protocol.md");
    let section = doc.split("## 控制连接").nth(1).expect("控制连接章节缺失");
    let section = section.split("\n## ").next().expect("章节边界");
    let mut doc_methods = BTreeSet::new();
    for line in section.lines() {
        if let Some(row) = line.trim_start().strip_prefix("| `") {
            if let Some(end) = row.find('`') {
                let m = &row[..end];
                if m != "method" {
                    doc_methods.insert(m.to_string());
                }
            }
        }
    }
    assert_eq!(
        doc_methods, methods,
        "protocol.md 控制方法表与 supervisor dispatch 不一致"
    );
}
