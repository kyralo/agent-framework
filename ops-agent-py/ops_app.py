"""IT 运维工单 Agent · Python 主入口。

与 Java 版 ops-agent-demo 完全同构:插件带策略(LLM、工具),基座管机制
(任务循环、RBAC、审批、检查点、RAG、事件流)。场景演示四种引擎能力的组合使用:

    RAG  — 运维知识库检索(内置 retrieval_*,AGENT_KIT_RAG=on 开启)
    工具 — query_alerts(只读) / run_command(危险 → 审批)
    审批 — 危险命令挂起,人工批准/拒绝(一次性令牌)
    RBAC — operator 角色可读可写,危险命令需确认

用法:
    AGENT_KIT_BASE=../agent-kit/core/target/release/agent-kit \\
    AGENT_KIT_RAG=on AGENT_KIT_MEMORY=on \\
    python3 ops_app.py [--task "任务"] [--deny]

真实模型（P0-1 验证）:
    OPENAI_API_KEY=... python3 ops_app.py --live --provider openai --model gpt-4o-mini
    ANTHROPIC_API_KEY=... python3 ops_app.py --live --provider anthropic
    GEMINI_API_KEY=... python3 ops_app.py --live --provider gemini
    # 本地 OpenAI 兼容服务 / mock：
    python3 ops_app.py --live --provider openai --base-url http://127.0.0.1:18080/v1 --model mock-1
"""
from __future__ import annotations

import os
import sys

_HERE = os.path.dirname(os.path.abspath(__file__))
_SDK = os.path.normpath(os.path.join(_HERE, "..", "agent-kit", "sdk-python"))
sys.path.insert(0, _SDK)

from agentkit import AgentKit, PluginRuntime  # noqa: E402

from ops_llm import OpsLlm  # noqa: E402
from ops_live import build_llm  # noqa: E402
from ops_tools import QueryAlertsTool, RunCommandTool  # noqa: E402

JVM_MANUAL = """JVM 调优手册:
1. 堆内存:-Xms 与 -Xmx 设为相同值,避免运行期动态扩容;堆上限一般不超过物理内存的 50%。
2. GC 选型:低延迟服务优先 ZGC(-XX:+UseZGC),通用服务用 G1;大堆低停顿场景 ZGC 收益最明显。
3. 元空间:-XX:MaxMetaspaceSize 默认无上限,建议显式设置,常见值 256m 至 512m。
4. 线程池:CPU 密集型核心线程数约等于核数,IO 密集型约为核数的 2 倍。
5. 故障排查:先用 jstat -gcutil 观察 GC 频率与耗时,再 jmap dump 堆快照,用 MAT 分析大对象与泄漏。"""

DEFAULT_TASKS = ("JVM 怎么调优?", "当前有什么告警?", "重启应用服务")


def run_task(kit: AgentKit, task: str, deny: bool, profile=None) -> None:
    r = kit.run(task, profile=profile)
    approvals = 0
    while r.suspended():
        approvals += 1
        print("[审批] 挂起: %s" % r.suspended_reason, flush=True)
        approve = not deny
        print("[审批] %s" % ("批准" if approve else "拒绝"), flush=True)
        r = kit.resume(r.resume_token, approve)
    print("[结果] %s" % r.answer, flush=True)
    tool_calls = [e.get("name") for e in r.events if e.get("type") == "tool_started"]
    print(
        "[指标] steps=%d status=%s approvals=%d tools=%s"
        % (r.steps, r.status, approvals, tool_calls),
        flush=True,
    )


def _flag(args, name: str, default=None):
    if name in args:
        i = args.index(name)
        # 后面紧跟另一个选项时视为缺值，避免把 "--deny" 当成 --provider/-task 的值。
        if i + 1 < len(args) and not args[i + 1].startswith("--"):
            return args[i + 1]
    return default


def main() -> None:
    args = sys.argv[1:]
    deny = "--deny" in args
    live = "--live" in args
    tasks = list(DEFAULT_TASKS)
    if "--task" in args:
        task = _flag(args, "--task")
        if not task:
            raise SystemExit('--task 需要一个任务字符串，例如 --task "当前有什么告警?"')
        tasks = [task]

    if live:
        provider = _flag(args, "--provider", "openai")
        llm = build_llm(provider, _flag(args, "--model"), _flag(args, "--base-url"))
        profile = "live"
        print("[ops] live model: %s" % llm.name(), flush=True)
    else:
        llm = OpsLlm()
        profile = None
        print("[ops] deterministic model: %s" % llm.name(), flush=True)

    plugin = PluginRuntime("ops-agent-py", llm=llm,
                           tools=[QueryAlertsTool(), RunCommandTool()], version="0.1.0")

    with AgentKit(manifest=os.path.join(_HERE, "manifest.toml"), plugin=plugin,
                  base=os.environ.get("AGENT_KIT_BASE")).start() as kit:
        print("[ops] base pid=%d" % kit.base_pid(), flush=True)
        print("[ops] status=%s" % kit.status(), flush=True)

        # 引导:先把运维手册灌入知识库,后面的 RAG 任务才有内容可检索。
        # 引擎的 RAG 由 AGENT_KIT_RAG=on 开启,关闭时内置 retrieval_add 不存在,跳过。
        if os.environ.get("AGENT_KIT_RAG", "").lower() == "on":
            print("\n=== 引导: 灌入运维知识库 ===", flush=True)
            run_task(kit, "写入知识库: " + JVM_MANUAL, deny=False, profile=profile)
        else:
            print("\n[引导] AGENT_KIT_RAG 未开启,跳过知识库灌入", flush=True)

        for task in tasks:
            print("\n=== 任务: %s ===" % task, flush=True)
            run_task(kit, task, deny, profile=profile)


if __name__ == "__main__":
    main()
