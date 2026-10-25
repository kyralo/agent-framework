"""四范式流水线入口: Planning → Tool Use → Multi-agent → Reflection。

用法:
  AGENT_KIT_BASE=../core/target/debug/agent-kit \
  python3 paradigm_app.py --manifest ../manifest.paradigm-py.json "write a spec"
"""
from __future__ import annotations

import os
import sys

_HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(_HERE))
sys.path.insert(0, _HERE)

from paradigm import ParadigmLlm, FetchDataTool

from agentkit import AgentKit, PluginRuntime


def main() -> None:
    manifest = "manifest.paradigm-py.json"
    for a in sys.argv[1:]:
        if a == "--manifest":
            i = sys.argv.index(a)
            manifest = sys.argv[i + 1]

    plugin = PluginRuntime("py-demo", llm=ParadigmLlm(), tools=[FetchDataTool()], version="0.1.0")
    with AgentKit(manifest=manifest, plugin=plugin).start() as kit:
        print("BASE_PID=%d" % kit.base_pid(), flush=True)
        r = kit.run("write a spec", profile="writer")
        while r.suspended():
            print("SUSPENDED: %s" % r.suspended_reason, flush=True)
            r = kit.resume(r.resume_token, True)
        # 打印事件流,展示四种范式的编排轨迹
        for e in r.events:
            t = e.get("type", "")
            if t == "todo_updated":
                print("PIPELINE_PLAN: pending=%s in_progress=%s done=%s" % (
                    e.get("pending"), e.get("in_progress"), e.get("done")), flush=True)
            elif t == "run_started" and e.get("parent_run_id"):
                print("PIPELINE_DELEGATE: child=%s profile=%s" % (e.get("run_id"), e.get("profile")), flush=True)
            elif t == "review_looped":
                print("PIPELINE_REVIEW: revision=%s passed=%s" % (e.get("revision"), e.get("passed")), flush=True)
            elif t == "tool_finished" and e.get("name") == "team_note_write":
                print("PIPELINE_TEAM_NOTE: checker shared its finding", flush=True)
        print("ANSWER: %s" % r.answer, flush=True)


if __name__ == "__main__":
    main()
