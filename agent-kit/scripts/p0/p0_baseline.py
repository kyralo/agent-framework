#!/usr/bin/env python3
"""P0-4 基线：64 并发 / TLS / 10MB 大载荷 / 控制断连 四组可重复测量。

用法：
  python3 scripts/p0/p0_baseline.py [--base core/target/debug/agent-kit] [--skip-tls] [--json]

口径：
  - 每组都启动真实 Rust 基座 + Python 插件，经控制连接下发 run；
  - 64 并发 = 单控制连接上 64 个并发 agent.run（不是 64 个连接）；
  - TLS 组复用同一拓扑，基座/Python 插件/控制客户端都走 TLS；
  - 10MB 组让工具返回 10MiB，验证 result_ref_bytes 溢盘后第二次模型调用的
    上下文不再内联大载荷（max_tool_message_bytes 应远小于 10MiB）；
  - 断连组用可切断 TCP 代理模拟 1s 控制链路中断，验证 SDK 重连重放。
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Dict, List, Optional

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import (  # noqa: E402
    BenchLlm, BigTool, Proxy, ToolThenAnswerLlm, connect_control, connect_plugin,
    manifest_llm_only, manifest_tools, start_base,
)
from agentkit.models import Role  # noqa: E402


def pct(values: List[float], q: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, int(round(q * (len(ordered) - 1)))))
    return ordered[idx]


def make_cert(root: str):
    cert = os.path.join(root, "cert.pem")
    key = os.path.join(root, "key.pem")
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
         "-keyout", key, "-out", cert, "-days", "1", "-subj", "/CN=localhost"],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    return cert, key


def case_concurrency(base_path: Optional[str], tls: bool) -> Dict[str, Any]:
    root = tempfile.mkdtemp(prefix="akit-bench-conc-")
    base = plugin = control = None
    try:
        cert = key = None
        if tls:
            cert, key = make_cert(root)
        manifest = manifest_llm_only("bench")
        base = start_base(manifest, base=base_path, root=root, tls_cert=cert, tls_key=key)
        llm = BenchLlm(delay=0.005)
        plugin = connect_plugin(base, "bench", llm)
        control = connect_control(base)

        n = 64
        latencies = [0.0] * n
        errors: List[BaseException] = []
        barrier = threading.Barrier(n + 1)

        def worker(i: int) -> None:
            try:
                barrier.wait()
                t0 = time.perf_counter()
                rr = control.run("task-%d" % i)
                latencies[i] = time.perf_counter() - t0
                assert rr.finished(), "task-%d status=%s" % (i, rr.status)
                assert rr.answer == "ok", "task-%d answer=%r" % (i, rr.answer)
            except BaseException as e:  # noqa: BLE001
                errors.append(e)

        threads = [threading.Thread(target=worker, args=(i,), daemon=True) for i in range(n)]
        for t in threads:
            t.start()
        wall0 = time.perf_counter()
        barrier.wait()
        for t in threads:
            t.join(timeout=60)
        wall = time.perf_counter() - wall0
        alive = [t for t in threads if t.is_alive()]
        if alive:
            errors.append(RuntimeError("%d worker(s) still alive" % len(alive)))
        if errors:
            raise errors[0]
        assert llm.calls == n, "LLM calls=%d, expected %d" % (llm.calls, n)
        return {
            "case": "concurrency_64_tls" if tls else "concurrency_64_plain",
            "n": n,
            "wall_s": round(wall, 4),
            "throughput_rps": round(n / wall, 2) if wall > 0 else 0.0,
            "p50_ms": round(pct(latencies, 0.50) * 1000, 2),
            "p95_ms": round(pct(latencies, 0.95) * 1000, 2),
            "p99_ms": round(pct(latencies, 0.99) * 1000, 2),
            "llm_calls": llm.calls,
            "errors": len(errors),
        }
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


def case_10mb(base_path: Optional[str]) -> Dict[str, Any]:
    root = tempfile.mkdtemp(prefix="akit-bench-10mb-")
    base = plugin = control = None
    try:
        manifest = manifest_tools("bench", result_ref_bytes=65536)
        base = start_base(manifest, base=base_path, root=root)
        llm = ToolThenAnswerLlm("big")
        tool = BigTool(10 * 1024 * 1024)
        plugin = connect_plugin(base, "bench", llm, [tool])
        control = connect_control(base)
        t0 = time.perf_counter()
        rr = control.run("big")
        elapsed = time.perf_counter() - t0
        assert rr.finished(), "status=%s" % rr.status
        assert rr.answer == "done", "answer=%r" % rr.answer
        assert llm.calls >= 2, "expected tool roundtrip + final answer, llm calls=%d" % llm.calls
        second = llm.seen[-1]
        tool_msgs = [m for m in second.messages if m.role == Role.TOOL]
        max_tool = max((len(m.content) for m in tool_msgs), default=0)
        context_chars = sum(len(m.content) for m in second.messages)
        assert max_tool < 256 * 1024, (
            "10MiB tool result must be spilled to a reference, but tool message is %d bytes" % max_tool
        )
        return {
            "case": "payload_10mb_blob",
            "run_s": round(elapsed, 4),
            "tool_size_mib": 10,
            "llm_calls": llm.calls,
            "max_tool_message_bytes": max_tool,
            "second_llm_context_chars": context_chars,
            "answer": rr.answer,
        }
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


def case_disconnect(base_path: Optional[str], blip: float = 1.0) -> Dict[str, Any]:
    root = tempfile.mkdtemp(prefix="akit-bench-disc-")
    base = plugin = proxy = control = None
    try:
        manifest = manifest_llm_only("bench", limits={"run_timeout_ms": 120000})
        base = start_base(manifest, base=base_path, root=root)
        llm = BenchLlm(delay=blip + 1.0)
        plugin = connect_plugin(base, "bench", llm)
        proxy = Proxy(base.host, base.port)
        control = connect_control(base, port=proxy.port)
        outcome: Dict[str, Any] = {}

        def run() -> None:
            try:
                outcome["result"] = control.run("disconnect")
            except BaseException as e:  # noqa: BLE001
                outcome["error"] = e

        t = threading.Thread(target=run, daemon=True)
        t.start()
        assert llm.started.wait(5.0), "LLM did not start"
        cut_at = time.perf_counter()
        proxy.cut()
        time.sleep(blip)
        proxy.restore()
        t.join(timeout=blip + 30)
        assert not t.is_alive(), "run did not recover"
        if "error" in outcome:
            raise outcome["error"]
        rr = outcome["result"]
        assert rr.finished(), "status=%s" % rr.status
        assert rr.answer == "ok", "answer=%r" % rr.answer
        assert llm.calls == 1, "run executed twice, llm calls=%d" % llm.calls
        return {
            "case": "control_disconnect_%gs" % blip,
            "blip_s": blip,
            "recovered_in_s": round(time.perf_counter() - cut_at, 3),
            "llm_calls": llm.calls,
            "answer": rr.answer,
        }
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


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", default=None, help="agent-kit binary")
    parser.add_argument("--skip-tls", action="store_true", help="skip TLS case (no openssl)")
    parser.add_argument("--json", action="store_true", help="print one JSON array")
    args = parser.parse_args()

    results: List[Dict[str, Any]] = []
    try:
        results.append(case_concurrency(args.base, tls=False))
        print("[bench] %s" % results[-1], file=sys.stderr)
        if not args.skip_tls and shutil.which("openssl"):
            results.append(case_concurrency(args.base, tls=True))
            print("[bench] %s" % results[-1], file=sys.stderr)
        results.append(case_10mb(args.base))
        print("[bench] %s" % results[-1], file=sys.stderr)
        results.append(case_disconnect(args.base))
        print("[bench] %s" % results[-1], file=sys.stderr)
    except Exception as e:  # noqa: BLE001
        print("[bench] FAIL: %s" % e, file=sys.stderr)
        return 1

    if args.json:
        print(json.dumps(results, ensure_ascii=False, indent=2))
    else:
        print("\nP0-4 baseline")
        print("| case | key metrics |")
        print("|---|---|")
        for r in results:
            if r["case"].startswith("concurrency"):
                metrics = "wall=%(wall_s)ss throughput=%(throughput_rps)s rps p50=%(p50_ms)sms p95=%(p95_ms)sms p99=%(p99_ms)sms" % r
            elif r["case"].startswith("payload"):
                metrics = "run=%(run_s)ss max_tool_msg=%(max_tool_message_bytes)dB ctx_chars=%(second_llm_context_chars)d" % r
            else:
                metrics = "recovered_in=%(recovered_in_s)ss llm_calls=%(llm_calls)d" % r
            print("| %s | %s |" % (r["case"], metrics))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
