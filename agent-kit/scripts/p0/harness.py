"""P0 演练/基准共用工具：真实 Rust 基座进程 + Python 插件 + 控制客户端。

只依赖标准库与仓库内 `sdk-python`；所有状态/工作目录都在临时目录，脚本结束清理。
"""
from __future__ import annotations

import json
import os
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from typing import Any, Dict, List, Optional, Tuple

HERE = os.path.dirname(os.path.abspath(__file__))
AGENT_KIT = os.path.dirname(os.path.dirname(HERE))  # .../agent-kit
sys.path.insert(0, os.path.join(AGENT_KIT, "sdk-python"))

from agentkit.entry import ControlClient  # noqa: E402
from agentkit.models import (  # noqa: E402
    CallContext, LlmRequest, LlmResponse, Message, Role, ToolCall, ToolResult, ToolSpec,
)
from agentkit.runtime import PluginRuntime  # noqa: E402
from agentkit.spi import LlmProvider, Tool  # noqa: E402


def find_base(explicit: Optional[str] = None) -> str:
    if explicit:
        return explicit
    env = os.environ.get("AGENT_KIT_BASE")
    if env:
        return env
    for rel in ("core/target/release/agent-kit", "core/target/debug/agent-kit"):
        path = os.path.join(AGENT_KIT, rel)
        if os.path.isfile(path) and os.access(path, os.X_OK):
            return path
    raise FileNotFoundError("agent-kit binary not found; run `cargo build` or set AGENT_KIT_BASE")


@dataclass
class Base:
    proc: subprocess.Popen
    host: str
    port: int
    token: str
    root: str
    state_dir: str
    work_dir: str
    manifest_path: str
    tls: bool = False

    def stop(self, kill: bool = False) -> None:
        if self.proc.poll() is not None:
            return
        if kill:
            self.proc.kill()
        else:
            try:
                if self.proc.stdin:
                    self.proc.stdin.close()
            except OSError:
                pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)

    def kill9(self) -> None:
        if self.proc.poll() is None:
            os.kill(self.proc.pid, signal.SIGKILL)
        self.proc.wait(timeout=5)


def start_base(
    manifest: Dict[str, Any],
    base: Optional[str] = None,
    root: Optional[str] = None,
    tls_cert: Optional[str] = None,
    tls_key: Optional[str] = None,
    env_extra: Optional[Dict[str, str]] = None,
) -> Base:
    base_bin = find_base(base)
    root = root or tempfile.mkdtemp(prefix="akit-p0-")
    state_dir = os.path.join(root, "state")
    work_dir = os.path.join(root, "work")
    os.makedirs(state_dir, exist_ok=True)
    os.makedirs(work_dir, exist_ok=True)
    manifest_path = os.path.join(root, "manifest.json")
    with open(manifest_path, "w", encoding="utf-8") as f:
        json.dump(manifest, f, indent=2)

    token = secrets.token_hex(16)
    env = dict(os.environ)
    env.update({
        "AGENT_KIT_TOKEN": token,
        "AGENT_KIT_STATE_DIR": state_dir,
        "AGENT_KIT_WORKDIR": work_dir,
        # 脚本自带宽限期，避免宿主环境把 AGENT_KIT_CONTROL_GRACE_MS 设成 0
        # 导致 15s 闪断演练在基座侧提前退出。
        "AGENT_KIT_CONTROL_GRACE_MS": "30000",
    })
    tls = bool(tls_cert and tls_key)
    if tls:
        env["AGENT_KIT_TLS_CERT"] = tls_cert
        env["AGENT_KIT_TLS_KEY"] = tls_key
    if env_extra:
        env.update(env_extra)

    proc = subprocess.Popen(
        [base_bin, "serve", "--manifest", manifest_path, "--listen", "127.0.0.1:0", "--exit-on-stdin-eof"],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=None, env=env,
    )
    addr = None
    assert proc.stdout is not None
    for _ in range(300):
        line = proc.stdout.readline()
        if not line:
            if proc.poll() is not None:
                raise RuntimeError("base exited before READY (code %s)" % proc.returncode)
            time.sleep(0.02)
            continue
        text = line.decode("utf-8", "replace").strip()
        if text.startswith("AGENT_KIT_READY "):
            addr = text[len("AGENT_KIT_READY "):]
            break
        sys.stderr.write("[base] %s\n" % text)
    if addr is None:
        proc.kill()
        raise RuntimeError("base did not print AGENT_KIT_READY")
    host, _, port = addr.rpartition(":")
    return Base(proc, host, int(port), token, root, state_dir, work_dir, manifest_path, tls)


def connect_plugin(base: Base, name: str = "bench", llm: Optional[LlmProvider] = None,
                   tools: Optional[List[Tool]] = None) -> PluginRuntime:
    plugin = PluginRuntime(name, llm=llm, tools=tools, max_in_flight=128)
    plugin.connect(base.host, base.port, base.token, retry_for_s=5.0,
                   tls=base.tls, tls_insecure=base.tls)
    threading.Thread(target=plugin.serve, daemon=True, name="p0-plugin").start()
    return plugin


def connect_control(base: Base, port: Optional[int] = None) -> ControlClient:
    return ControlClient.connect(base.host, port or base.port, base.token,
                                 tls=base.tls, tls_insecure=base.tls)


class BenchLlm(LlmProvider):
    """固定延迟/固定回答的模型；calls/seen 供幂等与基线断言。"""

    def __init__(self, delay: float = 0.0, answer: str = "ok"):
        self.delay = delay
        self.answer = answer
        self.calls = 0
        self.seen: List[LlmRequest] = []
        self.started = threading.Event()
        self.lock = threading.Lock()

    def name(self) -> str:
        return "bench"

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        self.started.set()
        with self.lock:
            self.calls += 1
            self.seen.append(request)
        if self.delay:
            time.sleep(self.delay)
        return LlmResponse(Message.assistant(self.answer))


class ToolThenAnswerLlm(LlmProvider):
    """第一次调用发起工具；看到工具结果后回固定答案。"""

    def __init__(self, tool_name: str, answer: str = "done", arguments: Optional[Dict[str, Any]] = None):
        self.tool_name = tool_name
        self.answer = answer
        self.arguments = arguments or {}
        self.calls = 0
        self.seen: List[LlmRequest] = []
        self.started = threading.Event()
        self.lock = threading.Lock()

    def name(self) -> str:
        return "bench-tool"

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        self.started.set()
        with self.lock:
            self.calls += 1
            self.seen.append(request)
        if any(m.role == Role.TOOL for m in request.messages):
            return LlmResponse(Message.assistant(self.answer))
        return LlmResponse(Message.assistant_tool_calls(
            [ToolCall("c1", self.tool_name, self.arguments)]))


class BigTool(Tool):
    def __init__(self, size: int = 10 * 1024 * 1024, name: str = "big"):
        self.size = size
        self.name = name

    def spec(self) -> ToolSpec:
        return ToolSpec(self.name, description="returns a large payload",
                        parameters={"type": "object"}, side_effect="read", timeout_ms=120000)

    def invoke(self, ctx: CallContext, args: Any) -> ToolResult:
        return ToolResult.ok("x" * self.size)


class SaveNoteTool(Tool):
    def __init__(self, path: str):
        self.path = path
        self.calls = 0
        self.lock = threading.Lock()

    def spec(self) -> ToolSpec:
        return ToolSpec("save_note", description="append a note",
                        parameters={"type": "object"}, side_effect="write", timeout_ms=5000)

    def invoke(self, ctx: CallContext, args: Any) -> ToolResult:
        with self.lock:
            self.calls += 1
        text = str((args or {}).get("text") or "")
        with open(self.path, "a", encoding="utf-8") as f:
            f.write(text + "\n")
        return ToolResult.ok("saved note: " + text)


class SaveFlowLlm(LlmProvider):
    """先调 save_note；看到 tool 结果后回最终答案（恢复后也成立）。"""

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        if any(m.role == Role.TOOL for m in request.messages):
            return LlmResponse(Message.assistant("saved: hello"))
        return LlmResponse(Message.assistant_tool_calls(
            [ToolCall("c1", "save_note", {"text": "hello"})]))

    def name(self) -> str:
        return "bench-save"


# ---------------------------------------------------------------- manifest 构造

def manifest_llm_only(plugin: str = "bench", limits: Optional[Dict[str, Any]] = None) -> Dict[str, Any]:
    lim = {"total_steps": 16, "max_depth": 1, "run_timeout_ms": 120000}
    if limits:
        lim.update(limits)
    return {
        "manifest_version": 1,
        "protocol_version": 1,
        "pipeline": {"connect_timeout_ms": 5000},
        "limits": lim,
        "profiles": {"default": {"max_steps": 8}},
        "layers": {
            "capability": {
                "llm": {"extensions": [{"plugin": plugin, "mode": "replace", "required": True}]},
            },
        },
    }


def manifest_tools(plugin: str = "bench", result_ref_bytes: int = 65536,
                   rbac: bool = False, state_store: Optional[str] = None) -> Dict[str, Any]:
    m = manifest_llm_only(plugin)
    m["limits"]["result_ref_bytes"] = result_ref_bytes
    m["limits"]["context_budget"] = 0
    m["layers"]["capability"]["tools"] = {
        "extensions": [{"plugin": plugin, "mode": "add", "required": True}],
    }
    if rbac:
        m["roles"] = {"operator": {"ask": ["save_note"]}}
        m["profiles"]["default"]["roles"] = ["operator"]
        m["layers"].setdefault("policy", {})["permission"] = {"builtin": "rbac"}
    if state_store:
        m["layers"].setdefault("foundation", {})["state_store"] = {"builtin": state_store}
    return m


# ---------------------------------------------------------------- 网络故障注入

class Proxy:
    """可切断/拒绝新连接的 TCP 代理；用于模拟控制链路闪断。"""

    def __init__(self, host: str, port: int):
        self.target = (host, port)
        self.listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(128)
        self.port = self.listener.getsockname()[1]
        self.blocked = False
        self.closed = False
        self.lock = threading.Lock()
        self.pairs: List[Tuple[socket.socket, socket.socket]] = []
        self.thread = threading.Thread(target=self._accept_loop, daemon=True, name="p0-proxy")
        self.thread.start()

    def _accept_loop(self) -> None:
        while not self.closed:
            try:
                client, _ = self.listener.accept()
            except OSError:
                return
            if self.blocked:
                try:
                    client.close()
                except OSError:
                    pass
                continue
            try:
                upstream = socket.create_connection(self.target, timeout=3.0)
            except OSError:
                try:
                    client.close()
                except OSError:
                    pass
                continue
            pair = (client, upstream)
            with self.lock:
                self.pairs.append(pair)
            threading.Thread(target=self._pump, args=(client, upstream, pair), daemon=True).start()
            threading.Thread(target=self._pump, args=(upstream, client, pair), daemon=True).start()

    def _pump(self, src: socket.socket, dst: socket.socket, pair: Tuple[socket.socket, socket.socket]) -> None:
        try:
            while True:
                data = src.recv(65536)
                if not data:
                    break
                dst.sendall(data)
        except OSError:
            pass
        finally:
            self._close_pair(pair)

    def _close_pair(self, pair: Tuple[socket.socket, socket.socket]) -> None:
        for sock in pair:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                sock.close()
            except OSError:
                pass
        with self.lock:
            if pair in self.pairs:
                self.pairs.remove(pair)

    def cut(self) -> None:
        self.blocked = True
        with self.lock:
            pairs = list(self.pairs)
            self.pairs.clear()
        for pair in pairs:
            self._close_pair(pair)

    def restore(self) -> None:
        self.blocked = False

    def close(self) -> None:
        self.closed = True
        self.cut()
        try:
            self.listener.close()
        except OSError:
            pass


def wait_for(predicate, timeout: float, interval: float = 0.02) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(interval)
    return predicate()
