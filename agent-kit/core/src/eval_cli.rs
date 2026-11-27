//! eval CLI：批量任务集评测，Pass@k / Pass^k 统计（TODO_PLAN P0-D / P1-4）。
//!
//! 任务集格式（JSON，`tasks` 数组或顶层裸数组均可）：
//!
//! ```json
//! { "tasks": [
//!     { "name": "时钟", "input": "what time is it",
//!       "expect": "starts:tool result: unix_time=",
//!       "profile": "default" }
//! ] }
//! ```
//!
//! `expect` 支持内置评测器的规则前缀（`contains:`/`exact:`/`starts:`/`ends:`，缺省 `contains`）
//! 与 `judge:<评判标准>` 前缀——LLM-as-judge 经当前模型层打分，严格口径：回答不以 PASS
//! 开头即 FAIL。judge 经 `--judge-profile <名>` 路由到该 profile 的模型（缺省全局主
//! 模型；自评偏差仍是已知限制）；传与被评任务相同的 profile 即可复现运行门口径。
//! echo 内置下开放式任务无法通过，属预期。
//!
//! 装配语义与 `run` 命令完全一致：清单声明了扩展才起管线等待接入；required 插件缺失 → 装配
//! 失败；optional 缺失 → 降级内置并打覆盖面 WARNING（此时评的是内置，结果不代表配置的模型/工具）。
//! 写类任务传 `--approve` 自动批准；`--state-dir` 隔离状态目录；`--json` 输出机器可读汇总。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use agent_kit::contracts::{Approval, ApprovalRequest, CallCtx, Evaluator, Event, EventSource, Frontend, LlmRequest, Message, RunStatus};
use agent_kit::defaults::{ContainsEvaluator, PromptFrontend};
use agent_kit::engine::run_loop::{self, RunRequest};
use agent_kit::error::{AgentError, Result};
use agent_kit::pipeline::PipelineServer;
use agent_kit::runtime::Runtime;

pub struct EvalTask {
    pub name: Option<String>,
    pub input: String,
    pub expect: String,
    pub profile: Option<String>,
}

pub struct EvalOpts {
    /// 自动批准写类工具的审批（否则沿用 PromptFrontend：非 TTY 下一律拒绝）。
    pub approve: bool,
    /// 覆盖 AGENT_KIT_STATE_DIR：eval 的检查点/事件不落入默认（可能是生产）状态目录。
    pub state_dir: Option<String>,
    /// 汇总以单条 JSON 输出到 stdout（进度仍走 stderr），CI 可直接解析。
    pub json: bool,
    /// judge 的模型路由：`judge:<标准>` 的打分经该 profile 的模型（缺省全局主模型）。
    /// 解决"运行门用 profile 模型而 CLI judge 用全局主模型"的口径差异——
    /// 传与被评任务相同的 profile 即可复现运行门口径。
    pub judge_profile: Option<String>,
}

/// 自动批准的前端：评测跑批用；不打印事件（进度由逐 run 行输出承担）。
struct AutoApproveFrontend;

impl Frontend for AutoApproveFrontend {
    fn name(&self) -> &str {
        "auto-approve"
    }

    fn attach(&self, _source: &dyn EventSource) {}

    fn approve(&self, _req: &ApprovalRequest) -> Approval {
        Approval::Granted
    }
}

/// 解析任务集：`{"tasks":[...]}` 或顶层 `[...]`。
pub fn parse_task_set(text: &str) -> Result<Vec<EvalTask>> {
    let v: Value = serde_json::from_str(text).map_err(|e| AgentError::Manifest(format!("task set is not valid JSON: {e}")))?;
    let items = match v.get("tasks").and_then(Value::as_array).cloned() {
        Some(a) => a,
        None if v.as_array().is_some() => v.as_array().cloned().unwrap_or_default(),
        None => {
            return Err(AgentError::Manifest(
                "task set must be {\"tasks\":[...]} or a top-level array".to_string(),
            ))
        }
    };
    let mut tasks = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let input = item
            .get("input")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AgentError::Manifest(format!("tasks[{i}].input (non-empty string) is required")))?;
        let expect = item
            .get("expect")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AgentError::Manifest(format!("tasks[{i}].expect (non-empty string) is required")))?;
        let profile = item.get("profile").and_then(Value::as_str).map(String::from);
        let name = item.get("name").and_then(Value::as_str).map(String::from);
        tasks.push(EvalTask { name, input: input.to_string(), expect: expect.to_string(), profile });
    }
    if tasks.is_empty() {
        return Err(AgentError::Manifest("task set has no tasks".to_string()));
    }
    Ok(tasks)
}

/// Pass@k（n==k 采样的无偏估计的退化形式）：k 次中任一次通过 → 1，否则 0。
pub fn pass_at_k(passed: &[bool]) -> f64 {
    if passed.is_empty() {
        return 0.0;
    }
    if passed.iter().any(|&p| p) { 1.0 } else { 0.0 }
}

/// Pass^k：k 次全部通过 → 1，否则 0（全链路可靠性的口径）。
pub fn pass_hat_k(passed: &[bool]) -> f64 {
    if passed.is_empty() {
        return 0.0;
    }
    if passed.iter().all(|&p| p) { 1.0 } else { 0.0 }
}

/// 判分：`judge:` 前缀走 LLM-as-judge（经当前模型层），其余交内置评测器的前缀规则。
/// 评测槽被清单关闭时回退 `ContainsEvaluator`，保证 eval 始终可用。
/// judge 调用消耗的 tokens 记入 `judge_tokens`（它不产生 LlmUsage 事件）。
fn verify(
    rt: &Runtime,
    task: &EvalTask,
    answer: &str,
    judge_tokens: &AtomicU64,
    judge_profile: Option<&str>,
) -> (bool, String) {
    if let Some(criteria) = task.expect.strip_prefix("judge:") {
        let ctx = CallCtx {
            session_id: String::new(),
            run_id: String::new(),
            call_id: String::new(),
            trace_id: String::new(),
            roles: vec![],
        };
        let req = LlmRequest {
            messages: vec![Message::user(format!(
                "你是严格的评审。根据评判标准判断回答是否合格。\n只输出 PASS 或 FAIL 开头，随后一行给出理由。\n\n任务输入：{}\n评判标准：{}\n回答：{}",
                task.input, criteria.trim(), answer
            ))],
            tools: vec![],
            status_bar: None,
            params: None,
            response_format: None,
        };
        // judge 模型路由：--judge-profile 指定则用该 profile 的模型，否则全局主模型。
        let judge_llm = judge_profile
            .and_then(|p| rt.profile(p).ok())
            .map(|p| rt.llm_for(&p))
            .unwrap_or_else(|| rt.llm.clone());
        return match judge_llm.complete(&ctx, &req) {
            Ok(resp) => {
                judge_tokens.fetch_add(resp.total_tokens, Ordering::SeqCst);
                let passed = resp.message.content.trim().to_uppercase().starts_with("PASS");
                let reason = resp.message.content.lines().next().unwrap_or("").to_string();
                (passed, format!("judge: {reason}"))
            }
            Err(e) => (false, format!("judge unavailable: {e}")),
        };
    }
    let evaluator: Arc<dyn Evaluator> = rt
        .evaluator
        .clone()
        .unwrap_or_else(|| Arc::new(ContainsEvaluator) as Arc<dyn Evaluator>);
    let report = evaluator.evaluate(&task.expect, answer);
    (report.passed, report.detail)
}

struct RunOutcome {
    pass: bool,
    steps: u32,
    status: String,
}

pub fn run(manifest_path: &str, task_set_path: &str, k: u32, opts: EvalOpts) -> Result<()> {
    let k = k.max(1);
    let text = std::fs::read_to_string(task_set_path)
        .map_err(|e| AgentError::Manifest(format!("cannot read task set '{task_set_path}': {e}")))?;
    let tasks = parse_task_set(&text)?;
    let manifest = Arc::new(agent_kit::manifest::Manifest::load(manifest_path)?);
    manifest.validate()?;

    if let Some(dir) = &opts.state_dir {
        std::env::set_var("AGENT_KIT_STATE_DIR", dir);
    }

    // 与 `run` 命令同一套装配语义：声明了扩展才起管线并等待接入。
    let plugins = manifest.declared_plugins();
    let pipeline = if plugins.is_empty() {
        None
    } else {
        let server = PipelineServer::start(manifest.clone(), &manifest.pipeline.listen)?;
        eprintln!("[pipeline] listening on {}", server.local_addr());
        let names: Vec<String> = plugins.keys().cloned().collect();
        for m in server.wait_for(&names, Duration::from_millis(manifest.pipeline.connect_timeout_ms)) {
            eprintln!("[eval] plugin '{m}' did not connect in time");
        }
        Some(server)
    };
    let frontend: Arc<dyn Frontend> = if opts.approve {
        Arc::new(AutoApproveFrontend)
    } else {
        Arc::new(PromptFrontend)
    };
    let rt = Runtime::build(&manifest, pipeline.as_ref(), frontend)?;

    // 覆盖面警告：声明了插件扩展但有未接入的 → 实际评的是内置降级，不是配置的模型/工具。
    if let Some(server) = &pipeline {
        let connected = plugins.keys().filter(|n| server.plugin(n).is_some()).count();
        if connected < plugins.len() {
            eprintln!("=====================================================================");
            eprintln!("WARNING: {}/{} declared plugin(s) connected. Builtin fallbacks ARE being", connected, plugins.len());
            eprintln!("WARNING: evaluated — results reflect builtins, NOT your configured model/tools.");
            eprintln!("=====================================================================");
        }
    }

    // token 统计：订阅总线精确累加（不依赖有界历史，长跑批不丢算）。
    let run_tokens = Arc::new(AtomicU64::new(0));
    {
        let counter = run_tokens.clone();
        rt.bus.subscribe(Box::new(move |e| {
            if let Event::LlmUsage { total_tokens, .. } = e {
                counter.fetch_add(*total_tokens, Ordering::SeqCst);
            }
        }));
    }
    let judge_tokens = Arc::new(AtomicU64::new(0));

    let mut task_reports: Vec<Value> = Vec::with_capacity(tasks.len());
    let mut any_pass = 0usize;
    let mut all_pass = 0usize;
    let mut total_steps = 0u64;
    let mut total_runs = 0u64;

    for (ti, task) in tasks.iter().enumerate() {
        match &task.name {
            Some(name) => eprintln!("task {}/{} \"{}\" expect={}", ti + 1, tasks.len(), name, task.expect),
            None => eprintln!("task {}/{} expect={}", ti + 1, tasks.len(), task.expect),
        }
        let mut passed_flags: Vec<bool> = Vec::with_capacity(k as usize);
        let mut outcomes: Vec<RunOutcome> = Vec::with_capacity(k as usize);
        for ki in 0..k {
            let req = RunRequest {
                input: task.input.clone(),
                profile: task.profile.clone(),
                session_id: None,
                roles: vec![],
                parent: None,
                continue_session: false,
            };
            let state = match run_loop::start(&rt, req) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("  run {}/{}: FAIL (run error: {e})", ki + 1, k);
                    passed_flags.push(false);
                    outcomes.push(RunOutcome { pass: false, steps: 0, status: "error".to_string() });
                    total_runs += 1;
                    continue;
                }
            };
            let status = format!("{:?}", state.status);
            let answer = state.answer.clone().unwrap_or_default();
            let (passed, detail) = verify(&rt, task, &answer, &judge_tokens, opts.judge_profile.as_deref());
            let note = if state.status != RunStatus::Finished {
                format!(" ({status})")
            } else {
                String::new()
            };
            eprintln!(
                "  run {}/{}: {} ({} steps){} {}",
                ki + 1,
                k,
                if passed { "PASS" } else { "FAIL" },
                state.steps,
                note,
                if passed { String::new() } else { format!("  {detail}") }
            );
            passed_flags.push(passed);
            outcomes.push(RunOutcome { pass: passed, steps: state.steps, status });
            total_steps += state.steps as u64;
            total_runs += 1;
        }
        let (pak, phk) = (pass_at_k(&passed_flags), pass_hat_k(&passed_flags));
        if pak > 0.0 {
            any_pass += 1;
        }
        if phk > 0.0 {
            all_pass += 1;
        }
        eprintln!("  → pass@k={:.0} pass^k={:.0}", pak, phk);
        task_reports.push(json!({
            "name": task.name,
            "input": task.input,
            "expect": task.expect,
            "profile": task.profile,
            "runs": outcomes.iter().map(|o| json!({"pass": o.pass, "steps": o.steps, "status": o.status})).collect::<Vec<_>>(),
            "pass_at_k": pak,
            "pass_hat_k": phk,
        }));
    }

    let total_tokens = run_tokens.load(Ordering::SeqCst) + judge_tokens.load(Ordering::SeqCst);
    let n = tasks.len() as f64;
    if opts.json {
        let report = json!({
            "k": k,
            "tasks": task_reports,
            "summary": {
                "tasks": tasks.len(),
                "runs": total_runs,
                "pass_at_k": any_pass as f64 / n,
                "pass_hat_k": all_pass as f64 / n,
                "avg_steps": if total_runs > 0 { total_steps as f64 / total_runs as f64 } else { 0.0 },
                "total_tokens": total_tokens,
            },
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", "-".repeat(60));
        println!(
            "Pass@k={:.3}  Pass^k={:.3}  (k={k}, tasks={}, runs={total_runs})",
            any_pass as f64 / n,
            all_pass as f64 / n,
            tasks.len()
        );
        if total_runs > 0 {
            println!("avg steps={:.2}  total tokens={total_tokens}", total_steps as f64 / total_runs as f64);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_set_accepts_object_and_bare_array() {
        let obj = r#"{"tasks":[{"input":"a","expect":"exact:a"},{"input":"b","expect":"judge:完整","profile":"p"}]}"#;
        let tasks = parse_task_set(obj).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[1].profile.as_deref(), Some("p"));

        let arr = r#"[{"input":"a","expect":"contains:a"}]"#;
        assert_eq!(parse_task_set(arr).unwrap().len(), 1);
    }

    #[test]
    fn task_set_rejects_missing_fields_and_empty() {
        assert!(parse_task_set(r#"{"tasks":[{"expect":"a"}]}"#).is_err(), "缺 input");
        assert!(parse_task_set(r#"{"tasks":[{"input":"a"}]}"#).is_err(), "缺 expect");
        assert!(parse_task_set(r#"{"tasks":[]}"#).is_err(), "空任务集");
        assert!(parse_task_set(r#"{"other":1}"#).is_err(), "无任务");
        assert!(parse_task_set("not json").is_err());
    }

    #[test]
    fn pass_metrics_degenerate_unbiased_estimator() {
        // n==k 采样下：任一通过 → pass@k=1；全部通过 → pass^k=1
        assert_eq!(pass_at_k(&[true, false]), 1.0);
        assert_eq!(pass_at_k(&[false, false]), 0.0);
        assert_eq!(pass_hat_k(&[true, true]), 1.0);
        assert_eq!(pass_hat_k(&[true, false]), 0.0);
        // 空集按 0 处理，不产生 NaN
        assert_eq!(pass_at_k(&[]), 0.0);
        assert_eq!(pass_hat_k(&[]), 0.0);
    }
}
