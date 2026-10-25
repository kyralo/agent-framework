"""演示应用入口：Python 拉起 Rust 基座，用 Python 实现替换模型层并新增工具。

用法：
  AGENT_KIT_BASE=../core/target/debug/agent-kit \
  PYTHONPATH=.. python3 demo_app.py --manifest ../manifest.py.json "greet Alice" "save hello"

遇到需要审批的工具时，应用自己决定批准还是拒绝：默认批准，加 --deny 则拒绝。
"""
from __future__ import annotations

import os
import sys

_HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(_HERE))  # sdk-python/ -> agentkit 包
sys.path.insert(0, _HERE)  # demo/ -> demo_llm 等

from demo_llm import DemoLlm  # noqa: E402
from demo_tools import GreetTool, NoteTool  # noqa: E402

from agentkit import AgentKit, PluginRuntime  # noqa: E402


def main() -> None:
    prompts = []
    manifest = "manifest.py.json"
    deny = False
    args = sys.argv[1:]
    i = 0
    while i < len(args):
        if args[i] == "--manifest":
            i += 1
            manifest = args[i]
        elif args[i] == "--deny":
            deny = True
        else:
            prompts.append(args[i])
        i += 1

    plugin = PluginRuntime("py-demo", llm=DemoLlm(), tools=[GreetTool(), NoteTool()], version="0.1.0")
    with AgentKit(manifest=manifest, plugin=plugin).start() as kit:
        print("BASE_PID=%d" % kit.base_pid(), flush=True)
        for prompt in prompts:
            r = kit.run(prompt)
            while r.suspended():
                print("SUSPENDED: %s" % r.suspended_reason, flush=True)
                r = kit.resume(r.resume_token, not deny)
            deltas = [e.get("text") for e in r.events if e.get("type") == "llm_delta"]
            if deltas:
                print("DELTAS=%s" % "|".join(deltas), flush=True)
            print(r.answer, flush=True)


if __name__ == "__main__":
    main()
