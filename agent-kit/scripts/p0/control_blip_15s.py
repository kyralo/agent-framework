#!/usr/bin/env python3
"""P0-3 混沌演练：控制在途 run 时切断控制链路 15s，验证 SDK 重连 + 原请求重放。

用法：
  python3 scripts/p0/control_blip_15s.py [--base core/target/debug/agent-kit] [--blip 15]

拓扑：
  ControlClient ── Proxy（可切断/拒绝新连接） ── Rust 基座
  Python 插件 ──────────────────────────────── Rust 基座（插件链路不受影响）

预期：基座在宽限期内保留运行；SDK 指数退避重连后重放同一请求 id，
运行只执行一次，最终拿到原结果。
"""
from __future__ import annotations

import argparse
import os
import shutil
import sys
import tempfile
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import (  # noqa: E402
    BenchLlm, Proxy, connect_control, connect_plugin, manifest_llm_only, start_base,
)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default=None, help="agent-kit binary")
    parser.add_argument("--blip", type=float, default=15.0, help="control link outage seconds")
    parser.add_argument("--llm-delay", type=float, default=20.0, help="LLM latency, must exceed blip")
    args = parser.parse_args()
    assert args.llm_delay > args.blip, "LLM delay must exceed the outage window"

    root = tempfile.mkdtemp(prefix="akit-blip-")
    manifest = manifest_llm_only("bench", limits={"run_timeout_ms": 120000})
    base = None
    plugin = None
    proxy = None
    control = None
    try:
        base = start_base(manifest, base=args.base, root=root)
        llm = BenchLlm(delay=args.llm_delay)
        plugin = connect_plugin(base, "bench", llm)
        proxy = Proxy(base.host, base.port)
        control = connect_control(base, port=proxy.port)
        print("[chaos] base pid=%d port=%d proxy=%d llm_delay=%.1fs" % (
            base.proc.pid, base.port, proxy.port, args.llm_delay))

        outcome = {}

        def run() -> None:
            try:
                outcome["result"] = control.run("blip")
            except Exception as e:  # noqa: BLE001
                outcome["error"] = e

        t = threading.Thread(target=run, name="blip-run")
        t.start()
        assert llm.started.wait(5.0), "LLM call did not start"
        print("[chaos] run in flight; cutting control link for %.0fs" % args.blip)
        cut_at = time.monotonic()
        proxy.cut()
        time.sleep(args.blip)
        proxy.restore()
        print("[chaos] link restored; waiting for SDK replay")
        t.join(timeout=args.llm_delay + 30)
        assert not t.is_alive(), "run did not recover after link restore"
        if "error" in outcome:
            raise outcome["error"]
        rr = outcome["result"]
        assert rr.finished(), "expected finished, got %s" % rr.status
        assert rr.answer == "ok", "unexpected answer: %r" % rr.answer
        assert llm.calls == 1, "run must not execute twice, llm calls=%d" % llm.calls
        elapsed = time.monotonic() - cut_at
        print("[chaos] recovered answer=%r llm_calls=%d outage=%.0fs total=%.1fs" % (
            rr.answer, llm.calls, args.blip, elapsed))
        print("[chaos] %.0fs control blip: PASS" % args.blip)
        return 0
    except Exception as e:  # noqa: BLE001
        print("[chaos] control blip: FAIL: %s" % e, file=sys.stderr)
        return 1
    finally:
        if control is not None:
            try:
                control.shutdown()
            except Exception:  # noqa: BLE001
                pass
            try:
                control.close()
            except Exception:  # noqa: BLE001
                pass
        if proxy is not None:
            proxy.close()
        if plugin is not None:
            try:
                plugin.close()
            except Exception:  # noqa: BLE001
                pass
        if base is not None:
            try:
                base.stop()
            except Exception:  # noqa: BLE001
                pass
        shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
