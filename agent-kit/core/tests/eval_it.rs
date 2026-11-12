//! eval CLI 的集成测试：验证文档同款命令真实可执行（docs_it 只查命令名存在，
//! 这里查行为）——纯内置清单跑通、required 插件缺失响亮失败、optional 缺失有覆盖面
//! 警告、--json 输出可解析。

use std::path::PathBuf;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_agent-kit");
const EVAL_MANIFEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../manifest.eval.json");

fn write_temp(name: &str, content: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "agent-kit-eval-it-{}-{}-{name}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::write(&path, content).unwrap();
    path
}

fn run_eval(manifest: &str, task_set: &std::path::Path, extra: &[&str]) -> std::process::Output {
    let mut args = vec!["eval", "--task-set", task_set.to_str().unwrap(), "--manifest", manifest];
    args.extend_from_slice(extra);
    Command::new(BIN).args(args).output().expect("spawn agent-kit eval")
}

#[test]
fn eval_documented_command_passes_on_pure_builtin_manifest() {
    // 与 docs/getting-started/integration.md 同款命令形态。
    let tasks = write_temp(
        "tasks.json",
        r#"{"tasks":[{"name":"回显","input":"hello","expect":"exact:echo: hello"},{"name":"必然失败","input":"hello","expect":"exact:echo: world"}]}"#,
    );
    let out = run_eval(EVAL_MANIFEST, &tasks, &["--k", "2"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    // 进度在 stderr，汇总在 stdout。
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    // 任务 1 两次全过、任务 2 两次全挂 → Pass@k=0.500 / Pass^k=0.500（逐任务全过占比）
    assert!(stdout.contains("Pass@k=0.500"), "{stdout}");
    assert!(stdout.contains("Pass^k=0.500"), "{stdout}");
    assert!(stderr.contains("→ pass@k=1 pass^k=1"), "{stderr}");
    assert!(stderr.contains("→ pass@k=0 pass^k=0"), "{stderr}");
    std::fs::remove_file(&tasks).ok();
}

#[test]
fn eval_fails_loudly_when_required_plugin_is_missing() {
    let manifest = write_temp(
        "manifest-required.json",
        r#"{"manifest_version":1,"protocol_version":1,
            "pipeline":{"connect_timeout_ms":150,"listen":"127.0.0.1:0"},
            "layers":{"capability":{"llm":{"extensions":[{"plugin":"ghost","mode":"replace","required":true}]}}}}"#,
    );
    let tasks = write_temp("tasks-required.json", r#"[{"input":"hi","expect":"exact:echo: hi"}]"#);
    let out = run_eval(manifest.to_str().unwrap(), &tasks, &[]);
    assert!(!out.status.success(), "required 插件缺失必须装配失败");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not connected for slot 'llm'"),
        "错误必须指名槽位: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::remove_file(&manifest).ok();
    std::fs::remove_file(&tasks).ok();
}

#[test]
fn eval_warns_when_optional_plugin_falls_back_to_builtin() {
    // optional 扩展没接入 → 照常跑但必须打覆盖面警告（禁止静默评内置）。
    let manifest = write_temp(
        "manifest-optional.json",
        r#"{"manifest_version":1,"protocol_version":1,
            "pipeline":{"connect_timeout_ms":150,"listen":"127.0.0.1:0"},
            "layers":{"capability":{"llm":{"extensions":[{"plugin":"ghost","mode":"replace"}]}}}}"#,
    );
    let tasks = write_temp("tasks-optional.json", r#"[{"input":"hi","expect":"exact:echo: hi"}]"#);
    let out = run_eval(manifest.to_str().unwrap(), &tasks, &[]);
    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("WARNING"), "{stderr}");
    assert!(stderr.contains("results reflect builtins"), "{stderr}");
    std::fs::remove_file(&manifest).ok();
    std::fs::remove_file(&tasks).ok();
}

#[test]
fn eval_json_output_is_machine_readable() {
    let tasks = write_temp("tasks-json.json", r#"[{"input":"hello","expect":"exact:echo: hello"}]"#);
    let out = run_eval(EVAL_MANIFEST, &tasks, &["--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let report: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout 不是合法 JSON: {e}\n{stdout}"));
    assert_eq!(report["summary"]["pass_at_k"], serde_json::json!(1.0));
    assert_eq!(report["summary"]["pass_hat_k"], serde_json::json!(1.0));
    assert_eq!(report["tasks"][0]["runs"][0]["pass"], serde_json::json!(true));
    std::fs::remove_file(&tasks).ok();
}
