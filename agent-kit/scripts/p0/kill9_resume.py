#!/usr/bin/env python3
"""P0-3 混沌演练：运行挂起后 kill -9 基座，重启并从检查点 resume。

用法：
  python3 scripts/p0/kill9_resume.py [--base core/target/debug/agent-kit]

验证：
  1. 写工具触发审批 → run 挂起，工具尚未执行；
  2. SIGKILL 基座（无优雅关停），检查点必须已落盘；
  3. 同一 state dir 重启基座，用 resume_token 批准恢复；
  4. 工具恰好执行一次，最终答案正确。
"""
from __future__ import annotations

import argparse
import os
import shutil
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import (  # noqa: E402
    SaveFlowLlm, SaveNoteTool, connect_control, connect_plugin, manifest_tools, start_base,
)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default=None, help="agent-kit binary (default: AGENT_KIT_BASE / release / debug)")
    args = parser.parse_args()

    root = tempfile.mkdtemp(prefix="akit-kill9-")
    manifest = manifest_tools(plugin="chaos", rbac=True, state_store="sqlite")
    note_path = os.path.join(root, "work", "note.txt")
    base = None
    control = None
    plugin = None
    base2 = None
    control2 = None
    plugin2 = None
    try:
        base = start_base(manifest, base=args.base, root=root)
        llm = SaveFlowLlm()
        tool = SaveNoteTool(note_path)
        plugin = connect_plugin(base, "chaos", llm, [tool])
        control = connect_control(base)
        print("[chaos] base pid=%d port=%d" % (base.proc.pid, base.port))

        rr = control.run("save hello", roles=["operator"])
        assert rr.suspended(), "expected suspended, got %s" % rr.status
        assert rr.resume_token, "suspended run must return a resume_token"
        assert not os.path.exists(note_path), "suspended tool must not execute before approval"
        print("[chaos] suspended run=%s token=%s..." % (rr.run_id, rr.resume_token[:16]))

        pid = base.proc.pid
        base.kill9()
        print("[chaos] SIGKILL base pid=%d (no graceful shutdown)" % pid)
        control.close()
        control = None
        plugin.close()
        plugin = None

        # 同一个 state dir 重启：sqlite 检查点必须能加载
        base2 = start_base(manifest, base=args.base, root=root)
        llm2 = SaveFlowLlm()
        tool2 = SaveNoteTool(note_path)
        plugin2 = connect_plugin(base2, "chaos", llm2, [tool2])
        control2 = connect_control(base2)
        print("[chaos] base restarted pid=%d port=%d" % (base2.proc.pid, base2.port))

        rr2 = control2.resume(rr.resume_token, True)
        assert rr2.finished(), "expected finished after resume, got %s" % rr2.status
        assert rr2.answer == "saved: hello", "unexpected answer: %r" % rr2.answer
        assert tool2.calls == 1, "tool must execute exactly once after resume, got %d" % tool2.calls
        with open(note_path, "r", encoding="utf-8") as f:
            lines = [line for line in f.read().splitlines() if line]
        assert lines == ["hello"], "note file content: %r" % lines
        print("[chaos] resumed answer=%r tool_calls=%d note=%r" % (rr2.answer, tool2.calls, lines))
        print("[chaos] kill -9 recovery: PASS")
        return 0
    except Exception as e:  # noqa: BLE001
        print("[chaos] kill -9 recovery: FAIL: %s" % e, file=sys.stderr)
        return 1
    finally:
        for c in (control2, control):
            if c is not None:
                try:
                    c.shutdown()
                except Exception:  # noqa: BLE001
                    pass
                try:
                    c.close()
                except Exception:  # noqa: BLE001
                    pass
        for p in (plugin2, plugin):
            if p is not None:
                try:
                    p.close()
                except Exception:  # noqa: BLE001
                    pass
        for b in (base2, base):
            if b is not None:
                try:
                    b.stop()
                except Exception:  # noqa: BLE001
                    pass
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
