#!/usr/bin/env python3
"""真实 Provider 烟测（P0-1）：真实模型 + 真实业务场景，验证 12 槽位抽象是否成立。

两个场景：
  ops     IT 运维工单：RAG 检索、只读告警查询、危险命令审批挂起/恢复。
  coding  临时 Python 项目：模型读文件、改 bug、跑测试（内置 file_* + run_command）。

provider 走 SDK 原生适配器：
  openai     OpenAI 兼容端点（OpenAI / Azure / Ollama / vLLM / 本地 mock）
  anthropic  Anthropic Messages API
  gemini     Gemini generateContent

用法：
  OPENAI_API_KEY=... python3 scripts/provider_smoke.py --provider openai --model gpt-4o-mini
  ANTHROPIC_API_KEY=... python3 scripts/provider_smoke.py --provider anthropic
  GEMINI_API_KEY=... python3 scripts/provider_smoke.py --provider gemini
  # 本地 mock（验证真实 HTTP/SSE/function-calling 管线，不验证模型能力）：
  python3 scripts/mock_llm.py 18080 &
  python3 scripts/provider_smoke.py --provider openai \
      --base-url http://127.0.0.1:18080/v1 --model mock-1

输出 JSON（stdout），人类摘要写 stderr。API key 不进 CI；这是手动/nightly secret job。
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
KIT = HERE.parent
REPO = KIT.parent

sys.path.insert(0, str(KIT / "sdk-python"))
sys.path.insert(0, str(REPO / "ops-agent-py"))

from agentkit import AgentKit, PluginRuntime  # noqa: E402
from ops_app import DEFAULT_TASKS, JVM_MANUAL  # noqa: E402
from ops_live import build_llm  # noqa: E402
from ops_tools import QueryAlertsTool, RunCommandTool  # noqa: E402


# ---------------------------------------------------------------- 公共


def find_base(explicit: str | None) -> str:
    candidates = [
        explicit,
        os.environ.get("AGENT_KIT_BASE"),
        str(KIT / "core/target/release/agent-kit"),
        str(KIT / "core/target/debug/agent-kit"),
    ]
    for c in candidates:
        if c and Path(c).is_file() and os.access(c, os.X_OK):
            return str(Path(c).resolve())
    raise SystemExit(
        "agent-kit base not found. Run `cargo build` in agent-kit/core, "
        "or pass --base /path/to/agent-kit."
    )


def run_one(kit: AgentKit, task: str, profile: str, deny: bool = False) -> dict:
    started = time.time()
    r = kit.run(task, profile=profile)
    approvals = 0
    while r.suspended():
        approvals += 1
        if approvals > 10:
            break
        r = kit.resume(r.resume_token, not deny)
    tools = [e.get("name") for e in r.events if e.get("type") == "tool_started"]
    return {
        "task": task,
        "status": r.status,
        "answer": r.answer,
        "steps": r.steps,
        "approvals": approvals,
        "tools": tools,
        "duration_ms": int((time.time() - started) * 1000),
        "run_id": r.run_id,
    }


def expected_tools(task: str) -> list[str] | None:
    """按内置任务关键词推断期望工具；无法识别时返回 None（strict 下不算通过）。"""
    if "写入知识库" in task:
        return ["retrieval_add"]
    if "调优" in task or "JVM" in task:
        return ["retrieval_search"]
    if "告警" in task or "状态" in task:
        return ["query_alerts"]
    if "重启" in task or "清理" in task:
        return ["run_command"]
    return None


def parse_task_spec(spec: str) -> tuple[str, list[str] | None]:
    """解析 --tasks 条目。

    默认按关键词推断期望工具；自定义任务可用 `任务::tool1,tool2` 显式声明，
    例如 `--tasks "回答告警::query_alerts"`。显式声明避免 --strict 对未知任务静默放行。
    """
    task, sep, tools = spec.rpartition("::")
    if sep and task.strip():
        names = [t.strip() for t in tools.split(",") if t.strip()]
        if names and all(re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", n) for n in names):
            return task.strip(), names
    return spec, expected_tools(spec)


def judge_results(results: list[dict], strict: bool, deny: bool = False) -> list[dict]:
    checks = []
    for rec in results:
        base_ok = rec["status"] == "finished" and bool(rec["answer"])
        expected = rec.get("expected_tools")
        note = ""
        if expected is None:
            # 自定义任务且未显式声明期望：strict 下判失败，而不是静默放行。
            missing = []
            approval_ok = True
            ok = base_ok and not strict
            if strict:
                note = "no expected tools; declare with 'task::tool1,tool2' or drop --strict"
        else:
            # --deny 时 run_command 被审批拒绝，引擎不会发 tool_started：
            # 只要确实发起过审批（approvals > 0），就视为该工具路径已覆盖。
            denied = {"run_command"} if deny else set()
            missing = [t for t in expected if t not in rec["tools"] and t not in denied]
            need_approval = "run_command" in expected
            approval_ok = (rec["approvals"] > 0) if need_approval else True
            ok = base_ok and (not strict or (not missing and approval_ok))
        checks.append({
            "task": rec["task"],
            "ok": ok,
            "status": rec["status"],
            "expected_tools": expected or [],
            "actual_tools": rec["tools"],
            "missing_tools": missing,
            "approvals": rec["approvals"],
            "deny": deny,
            "note": note,
        })
    return checks


# ---------------------------------------------------------------- ops 场景


def run_ops(args, base: str) -> dict:
    state_dir = tempfile.mkdtemp(prefix="akit-smoke-ops-")
    os.environ["AGENT_KIT_STATE_DIR"] = os.path.join(state_dir, "state")
    os.environ["AGENT_KIT_WORKDIR"] = os.path.join(state_dir, "work")
    os.makedirs(os.environ["AGENT_KIT_WORKDIR"], exist_ok=True)
    # RAG 是运维场景的一部分；显式开启，避免依赖外部 shell 环境。
    os.environ["AGENT_KIT_RAG"] = "on"

    llm = build_llm(args.provider, args.model, args.base_url)
    plugin = PluginRuntime("ops-agent-py", llm=llm,
                           tools=[QueryAlertsTool(), RunCommandTool()], version="0.1.0")

    tasks = list(args.tasks) if args.tasks else list(DEFAULT_TASKS)
    results = []
    with AgentKit(manifest=str(REPO / "ops-agent-py" / "manifest.toml"),
                  plugin=plugin, base=base).start() as kit:
        # 先灌知识库（真实模型会走 retrieval_add；mock 也覆盖这条路径）。
        preload = run_one(kit, "写入知识库: " + JVM_MANUAL, "live", deny=False)
        preload["expected_tools"] = ["retrieval_add"]
        results.append(preload)
        for spec in tasks:
            task, expected = parse_task_spec(spec)
            rec = run_one(kit, task, "live", deny=args.deny)
            rec["expected_tools"] = expected
            results.append(rec)

    checks = judge_results(results, args.strict, deny=args.deny)
    return {
        "scenario": "ops",
        "provider": args.provider,
        "model": llm.name(),
        "base": base,
        "state_dir": state_dir,
        "results": results,
        "checks": checks,
        "passed": all(c["ok"] for c in checks),
    }


# ---------------------------------------------------------------- coding 场景


CODING_CALC = """def add(a, b):
    return a - b
"""

CODING_TEST = """import unittest

from calc import add


class CalcTest(unittest.TestCase):
    def test_add(self):
        self.assertEqual(add(2, 3), 5)
        self.assertEqual(add(-1, 1), 0)


if __name__ == "__main__":
    unittest.main()
"""

CODING_PROMPT = (
    "Read calc.py and test_calc.py. calc.py has a bug: add(2,3) returns -1. "
    "Fix calc.py so the tests pass. Only modify calc.py. "
    "Run `python3 test_calc.py` to verify before you finish."
)

CODING_SYSTEM = (
    "You are a careful coding agent. Use file_read to inspect files, file_edit or "
    "file_write to fix the bug, and run_command to run tests. Keep the change minimal."
)


def run_coding(args, base: str) -> dict:
    work = tempfile.mkdtemp(prefix="akit-smoke-coding-")
    Path(work, "calc.py").write_text(CODING_CALC, encoding="utf-8")
    Path(work, "test_calc.py").write_text(CODING_TEST, encoding="utf-8")
    os.environ["AGENT_KIT_STATE_DIR"] = os.path.join(work, "state")
    os.environ["AGENT_KIT_WORKDIR"] = work
    # `--scenario all` 时 ops 会把 RAG 打开；coding 只需要文件工具，关掉避免干扰。
    os.environ["AGENT_KIT_RAG"] = "off"

    manifest = {
        "manifest_version": 1,
        "protocol_version": 1,
        "limits": {"total_steps": 16, "context_budget": 24000, "llm_timeout_ms": 120000},
        "roles": {"admin": {"allow": ["*"]}},
        "profiles": {
            "default": {"max_steps": 12, "roles": ["admin"], "system_prompt": CODING_SYSTEM}
        },
        "layers": {
            "capability": {
                "llm": {"extensions": [{"plugin": "smoke", "mode": "replace", "required": True}]}
            },
            "policy": {
                # 不显式选 rbac 时默认是 read_only，admin 角色不生效，
                # 模型调 run_command 会得到 "marked dangerous" 的拒绝。
                "permission": {"builtin": "rbac"}
            },
            "foundation": {
                "sandbox": {"builtin": "local", "config": {"workdir": work}},
                "state_store": {"builtin": "sqlite"},
            },
        },
    }
    manifest_path = Path(work, "manifest.json")
    manifest_path.write_text(json.dumps(manifest, indent=2), encoding="utf-8")

    llm = build_llm(args.provider, args.model, args.base_url)
    plugin = PluginRuntime("smoke", llm=llm, version="0.1.0")

    with AgentKit(manifest=str(manifest_path), plugin=plugin, base=base).start() as kit:
        result = run_one(kit, CODING_PROMPT, "default", deny=args.deny)

    test = subprocess.run(
        [sys.executable, "test_calc.py"],
        cwd=work, capture_output=True, text=True, timeout=60,
    )
    tools = result["tools"]
    mutate = [t for t in tools if t in ("file_edit", "file_write")]
    ok = (
        result["status"] == "finished"
        and bool(result["answer"])
        and test.returncode == 0
        and (not args.strict or bool(mutate))
    )
    return {
        "scenario": "coding",
        "provider": args.provider,
        "model": llm.name(),
        "base": base,
        "work_dir": work,
        "result": result,
        "test_returncode": test.returncode,
        "test_stdout": test.stdout[-2000:],
        "test_stderr": test.stderr[-2000:],
        "checks": [{
            "task": "fix calc.py",
            "ok": ok,
            "status": result["status"],
            "mutating_tools": mutate,
            "test_returncode": test.returncode,
        }],
        "passed": ok,
    }


# ---------------------------------------------------------------- main


def main() -> int:
    p = argparse.ArgumentParser(description="Real-provider smoke test for agent-kit")
    p.add_argument("--provider", choices=["openai", "anthropic", "gemini"], default="openai")
    p.add_argument("--model", default=None)
    p.add_argument("--base-url", default=None,
                   help="OpenAI-compatible base URL (also useful for local mock)")
    p.add_argument("--base", default=None, help="path to agent-kit binary")
    p.add_argument("--scenario", choices=["ops", "coding", "all"], default="ops")
    p.add_argument("--tasks", nargs="*", default=None,
                   help="ops tasks (default: JVM/告警/重启 three tasks); "
                        "custom task can declare expected tools: 'task::tool1,tool2'")
    p.add_argument("--deny", action="store_true", help="reject approvals instead of approving")
    p.add_argument("--strict", action="store_true",
                   help="require expected tool calls; unknown custom tasks fail unless "
                        "declared with 'task::tool1,tool2'")
    p.add_argument("--out", default=None, help="write JSON report to this path")
    args = p.parse_args()

    base = find_base(args.base)
    reports = []
    if args.scenario in ("ops", "all"):
        reports.append(run_ops(args, base))
    if args.scenario in ("coding", "all"):
        reports.append(run_coding(args, base))

    report = {
        "provider": args.provider,
        "base": base,
        "scenario": args.scenario,
        "strict": args.strict,
        "reports": reports,
        "passed": all(r["passed"] for r in reports),
    }
    text = json.dumps(report, ensure_ascii=False, indent=2)
    if args.out:
        Path(args.out).write_text(text, encoding="utf-8")
    print(text)
    for r in reports:
        print("[%s] %s" % (r["scenario"], "PASS" if r["passed"] else "FAIL"), file=sys.stderr)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
