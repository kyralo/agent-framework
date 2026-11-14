use std::process::exit;
use std::sync::Arc;
use std::time::Duration;

use agent_kit::contracts::RunStatus;
use agent_kit::defaults::PromptFrontend;
use agent_kit::engine::supervisor;
use agent_kit::error::{AgentError, Result};
use agent_kit::manifest::Manifest;
use agent_kit::pipeline::PipelineServer;
use agent_kit::runtime::Runtime;

mod eval_cli;

const USAGE: &str = "usage:
  agent-kit validate [--manifest manifest.json]
  agent-kit run \"<prompt>\" [--manifest manifest.json] [--expect <substring>]
  agent-kit serve [--manifest manifest.json] [--listen host:port] [--exit-on-stdin-eof] [--log-format json]
  agent-kit inspect [--manifest manifest.json] [--session <id>] [--run <id>]
  agent-kit attribute [--run <id>]
  agent-kit eval --task-set tasks.json [--k 5] [--manifest manifest.json] [--approve] [--state-dir dir] [--judge-profile <name>] [--json]
  agent-kit backup [--state-dir dir] --out dir
  agent-kit restore --from dir [--state-dir dir] [--force]
    serve: launched by an entry process. Prints AGENT_KIT_READY <addr> on stdout.
    inspect: view sessions, runs, and event streams.
    eval: run each task k times; report Pass@k / Pass^k / avg steps / total tokens.
    backup: consistent SQLite snapshot + blobs + SHA-256 manifest (state dir only).
    restore: verify checksums then restore into an empty state dir (--force to overwrite).
    env AGENT_KIT_TOKEN, if set, must be presented by every connection.
    env AGENT_KIT_LOG_FORMAT=json for structured logging.";

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(|s| s.as_str())
}

fn state_dir_path(args: &[String]) -> std::path::PathBuf {
    flag(args, "--state-dir")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(
                std::env::var("AGENT_KIT_STATE_DIR").unwrap_or_else(|_| ".agent-kit-state".to_string()),
            )
        })
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e}");
        exit(1);
    }
}

fn real_main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let manifest_path = flag(&args, "--manifest").unwrap_or("manifest.json");

    // 结构化 JSON 日志：所有 eprintln 改为 JSON 行输出到 stderr。
    if flag(&args, "--log-format").map(|v| v == "json").unwrap_or(false)
        || std::env::var("AGENT_KIT_LOG_FORMAT").map(|v| v == "json").unwrap_or(false)
    {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        eprintln!("{}", agent_kit::engine::structured_log_line(ts, "info", "structured_logging_enabled"));
    }

    match args.first().map(|s| s.as_str()) {
        Some("validate") => {
            let m = Manifest::load(manifest_path)?;
            m.validate()?;
            println!("manifest ok: {manifest_path}");
            Ok(())
        }
        Some("serve") => supervisor::serve_base(
            manifest_path,
            flag(&args, "--listen"),
            args.iter().any(|a| a == "--exit-on-stdin-eof"),
        ),
        Some("attribute") => {
            let run_id = flag(&args, "--run").unwrap_or("");
            attribute(run_id)
        }
        Some("inspect") => {
            let manifest = Arc::new(Manifest::load(manifest_path)?);
            manifest.validate()?;
            inspect(manifest_path, flag(&args, "--session"), flag(&args, "--run"))
        }
        Some("run") => {
            let prompt = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .ok_or_else(|| AgentError::Manifest(USAGE.to_string()))?;
            run(manifest_path, prompt, flag(&args, "--expect"))
        }
        Some("backup") => {
            let out = flag(&args, "--out")
                .ok_or_else(|| AgentError::Manifest("backup requires --out <dir>".to_string()))?;
            let state = state_dir_path(&args);
            let m = agent_kit::backup::backup(&state, std::path::Path::new(out))?;
            println!(
                "backup ok: {} file(s), format v{} -> {}",
                m.files.len(),
                m.format_version,
                out
            );
            Ok(())
        }
        Some("restore") => {
            let from = flag(&args, "--from")
                .ok_or_else(|| AgentError::Manifest("restore requires --from <dir>".to_string()))?;
            let state = state_dir_path(&args);
            let n = agent_kit::backup::restore(
                std::path::Path::new(from),
                &state,
                args.iter().any(|a| a == "--force"),
            )?;
            println!("restore ok: {} file(s) -> {}", n, state.display());
            Ok(())
        }
        Some("eval") => {
            let task_set = flag(&args, "--task-set").unwrap_or("");
            if task_set.is_empty() {
                return Err(AgentError::Manifest("eval requires --task-set <tasks.json>".to_string()));
            }
            let k: u32 = flag(&args, "--k").and_then(|s| s.parse().ok()).unwrap_or(1);
            let opts = eval_cli::EvalOpts {
                judge_profile: flag(&args, "--judge-profile").map(String::from),
                approve: args.iter().any(|a| a == "--approve"),
                state_dir: flag(&args, "--state-dir").map(String::from),
                json: args.iter().any(|a| a == "--json"),
            };
            eval_cli::run(manifest_path, task_set, k, opts)
        }
        _ => Err(AgentError::Manifest(USAGE.to_string())),
    }
}


/// 失败归因（§7.5.2）：从事件日志回放轨迹，定位首个偏离步骤。
fn attribute(run_id: &str) -> Result<()> {
    if run_id.is_empty() {
        println!("usage: agent-kit attribute --run <run_id>");
        return Ok(());
    }
    let dir = std::env::var("AGENT_KIT_STATE_DIR").unwrap_or_else(|_| ".agent-kit-state".to_string());
    let db_path = std::path::Path::new(&dir).join("agent-kit.db");
    if !db_path.exists() {
        println!("no event database at {db_path:?}\n提示: 事件持久化仅在 state_store=sqlite 时启用。");
        return Ok(());
    }
    let store = agent_kit::defaults::SqliteStateStore::new(&db_path)?;
    let events = store.load_events(run_id)?;
    if events.is_empty() {
        println!("no events found for run {run_id}");
        return Ok(());
    }
    println!("轨迹回放({} 个事件):", events.len());
    println!("{}", "-".repeat(70));
    let mut first_error: Option<(usize, String)> = None;
    for (i, e) in events.iter().enumerate() {
        let et = e.get("type").and_then(|v| v.as_str()).unwrap_or("?");
        let line = match et {
            "run_started" => format!("[{i}] START profile={}", e.get("profile").and_then(|v| v.as_str()).unwrap_or("?")),
            "tool_started" => format!("[{i}] TOOL_START {}", e.get("name").and_then(|v| v.as_str()).unwrap_or("?")),
            "tool_finished" => {
                let is_err = e.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
                let name = e.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                if is_err && first_error.is_none() {
                    first_error = Some((i, format!("tool '{name}' returned error")));
                }
                format!("[{i}] TOOL_END {name} {}", if is_err { "ERROR" } else { "ok" })
            }
            "run_failed" => {
                if first_error.is_none() {
                    first_error = Some((i, format!("run failed: {}", e.get("reason").and_then(|v| v.as_str()).unwrap_or("?"))));
                }
                format!("[{i}] FAILED")
            }
            "run_finished" => format!("[{i}] FINISHED"),
            _ => format!("[{i}] {et}"),
        };
        println!("{line}");
    }
    println!("{}", "-".repeat(70));
    match first_error {
        Some((idx, desc)) => println!("首个偏离: 事件[{idx}] — {desc}\n  后续错误往往是连锁反应,修复此处最可能根治。"),
        None => println!("未发现显式错误事件"),
    }
    Ok(())
}

/// 查看运行状态：会话的运行树(run 列表)与事件回放。数据源 sqlite。
fn inspect(manifest_path: &str, session_id: Option<&str>, run_id: Option<&str>) -> Result<()> {
    use agent_kit::contracts::StateStore as _;
    let dir = std::env::var("AGENT_KIT_STATE_DIR").unwrap_or_else(|_| ".agent-kit-state".to_string());
    let db_path = std::path::Path::new(&dir).join("agent-kit.db");
    if !db_path.exists() {
        println!("no event database at {db_path:?}\n提示: 事件日志库在 AGENT_KIT_STATE_DIR/agent-kit.db——用同一状态目录运行过基座后才有数据。");
        return Ok(());
    }
    let store = agent_kit::defaults::SqliteStateStore::new(&db_path)?;

    if let Some(sid) = session_id {
        println!("会话 {sid} 的运行:");
        println!("{}", "-".repeat(60));
        // 检查点在本地 sqlite 时列 runs；否则回退 run_index（事件日志镜像，全后端可用）。
        let rows = store.list_runs(sid)?;
        if rows.is_empty() {
            for (rid, status, steps) in store.list_indexed_runs(sid)? {
                let steps = steps.map(|s| s.to_string()).unwrap_or_else(|| "-".into());
                println!("  {rid}  {status:<10} steps={steps}");
            }
        } else {
            for (rid, status, steps) in rows {
                println!("  {rid}  {status:<10} steps={steps}");
            }
        }
    } else if let Some(rid) = run_id {
        // 运行详情 + 事件回放。检查点在远端 state_store 时本地无 runs 数据——只有事件。
        if let Some(state) = store.load_run(rid)? {
            println!("运行 {rid}: status={:?} steps={} profile={} depth={}",
                state.status, state.steps, state.profile, state.depth);
            if let Some(p) = &state.parent_run_id {
                println!("  parent: {p}");
            }
            println!("  messages: {}", state.messages.len());
        } else {
            println!("(本地无该运行的检查点: 检查点在远端 state_store,或该 run 由内存后端执行)");
        }
        println!("{}", "-".repeat(60));
        let events = store.load_events(rid)?;
        if events.is_empty() {
            println!("  (无事件记录)");
        } else {
            println!("事件回放({} 条):", events.len());
            for (i, e) in events.iter().enumerate() {
                let et = e.get("type").and_then(|v| v.as_str()).unwrap_or("?");
                println!("  [{i:>3}] {et}");
            }
        }
    } else {
        println!("用法:\n  agent-kit inspect --session <id>  会话的运行列表\n  agent-kit inspect --run <id>      运行详情+事件回放");
        let _ = manifest_path;
    }
    Ok(())
}

fn run(manifest_path: &str, prompt: &str, expect: Option<&str>) -> Result<()> {
    let manifest = Arc::new(Manifest::load(manifest_path)?);
    manifest.validate()?;

    // 只有清单里声明了扩展，才启动消息管线并等待插件接入。
    let plugins = manifest.declared_plugins();
    let pipeline = if plugins.is_empty() {
        None
    } else {
        let server = PipelineServer::start(manifest.clone(), &manifest.pipeline.listen)?;
        eprintln!("[pipeline] listening on {}", server.local_addr());
        let names: Vec<String> = plugins.keys().cloned().collect();
        for m in server.wait_for(&names, Duration::from_millis(manifest.pipeline.connect_timeout_ms)) {
            eprintln!("[pipeline] plugin '{m}' did not connect in time");
        }
        Some(server)
    };

    // CLI 交互审批：终端上对写类工具问 y/n；stdin 不是终端时直接拒绝。
    let rt = Runtime::build(&manifest, pipeline.as_ref(), Arc::new(PromptFrontend))?;
    let state = rt.run(prompt)?;
    if state.status == RunStatus::Suspended {
        return Err(AgentError::Stopped("run is waiting for approval; use a control connection to resume it".to_string()));
    }
    let answer = state.answer.unwrap_or_default();
    println!("{answer}");

    if let (Some(expected), Some(ev)) = (expect, &rt.evaluator) {
        let report = ev.evaluate(expected, &answer);
        eprintln!("[eval] passed={} {}", report.passed, report.detail);
        if !report.passed {
            exit(2);
        }
    }
    Ok(())
}

#[cfg(test)]
mod log_tests {
    use agent_kit::engine::structured_log_line as json_log_line;

    #[test]
    fn structured_log_line_is_valid_json() {
        let line = json_log_line(1700000000000, "info", "structured_logging_enabled");
        let v: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        assert_eq!(v["level"], "info");
        assert_eq!(v["msg"], "structured_logging_enabled");
        assert_eq!(v["ts"], 1700000000000u64);
    }
}
