"""插件连接的运行时：把业务实现的抽象接口，经消息管线挂到骨架对应槽位上。

调用是多路复用的：读循环只收帧，每个请求交给线程池并发执行（上限 max_in_flight），
写出统一加锁。内核超时后发 cancel 帧，对应的 CallContext 被标记为已取消。
声明 streaming() 的模型层可经 DeltaEmitter 发流式增量。
"""
from __future__ import annotations

import socket
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from collections import OrderedDict
from typing import Dict, List, Optional

from .models import CallContext, LlmRequest, LlmResponse
from .protocol import Envelope, Kind, read_frame, write_frame
from .spi import DeltaEmitter, Hook, LlmProvider, PermissionPolicy, Tool


class _LiveDeltaEmitter(DeltaEmitter):
    """把增量直接写成 event 帧；与最终响应的顺序由同一线程内的写锁保证。"""

    def __init__(self, runtime: "PluginRuntime", request_id: str, seq: List[int], lock: threading.Lock, sock: socket.socket):
        self._runtime = runtime
        self._request_id = request_id
        self._seq = seq
        self._lock = lock
        self._sock = sock

    def text(self, delta: str) -> None:
        env = Envelope.event(self._request_id, "llm.delta", {"seq": self._seq[0], "text": delta})
        self._seq[0] += 1
        with self._lock:
            write_frame(self._sock, env)


class PluginRuntime:
    def __init__(self, name: str,
                 llm: Optional[LlmProvider] = None,
                 tools: Optional[List[Tool]] = None,
                 permission: Optional["PermissionPolicy"] = None,
                 hooks: Optional[List["Hook"]] = None,
                 version: str = "0.0.0",
                 max_in_flight: int = 16):
        if llm is None and not tools and permission is None and not hooks:
            raise ValueError("nothing to register: set llm, tools, permission or hooks")
        self.name = name
        self.version = version
        self.llm = llm
        self.permission = permission
        self.hooks = hooks or []
        self.max_in_flight = max(1, max_in_flight)
        self.tools: Dict[str, Tool] = {}
        for t in tools or []:
            if t.spec().name in self.tools:
                raise ValueError("duplicate tool name: %s" % t.spec().name)
            self.tools[t.spec().name] = t
        self._sock: Optional[socket.socket] = None
        self._write_lock = threading.Lock()
        self._active: Dict[str, CallContext] = {}
        # 增量历史的基准缓存：基准 id -> 完整消息列表（LRU，最多 8 条基准线）。
        self._history: "OrderedDict[str, List]" = OrderedDict()
        self._history_lock = threading.Lock()
        self._executor: Optional[ThreadPoolExecutor] = None

    # ---- 连接与握手 ----

    def connect(self, host: str, port: int, token: Optional[str] = None, retry_for_s: float = 5.0) -> None:
        deadline = time.monotonic() + retry_for_s
        while True:
            try:
                sock = socket.create_connection((host, port), timeout=1.0)
                sock.settimeout(None)
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                break
            except OSError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.1)
        self._sock = sock
        self._handshake(token)

    def _handshake(self, token: Optional[str]) -> None:
        implements = []
        if self.llm is not None:
            implements.append({"slot": "llm", "mode": "replace"})
        if self.permission is not None:
            implements.append({"slot": "permission", "mode": "replace"})
        for _ in self.hooks:
            implements.append({"slot": "hooks", "mode": "intercept"})
        if self.tools:
            implements.append({
                "slot": "tools", "mode": "add",
                "tools": [t.spec().to_dict() for t in self.tools.values()],
            })
        hello = {
            "protocol": 1,
            "role": "plugin",
            "plugin": self.name,
            "version": self.version,
            "capabilities": {
                "multiplex": True,
                "cancel": True,
                "streaming": self.llm is not None and self.llm.streaming(),
                "incremental_history": True,
            },
            "max_in_flight": self.max_in_flight,
            "implements": implements,
        }
        if token is not None:
            hello["token"] = token
        assert self._sock is not None
        write_frame(self._sock, Envelope.hello("hello-1", hello))
        ack = read_frame(self._sock)
        if ack is None or ack.kind is not Kind.HELLO_ACK:
            raise ConnectionError("handshake failed: expected hello_ack")
        err = (ack.payload or {}).get("error")
        if err:
            raise ConnectionError("handshake refused: %s" % err)
        for r in (ack.payload or {}).get("rejected") or []:
            sys.stderr.write("[plugin %s] slot rejected: %s - %s\n" % (self.name, r.get("slot"), r.get("reason")))
        if not (ack.payload or {}).get("accepted"):
            raise ConnectionError("handshake failed: no slot accepted (check manifest.json)")

    # ---- 服务循环 ----

    def serve(self) -> None:
        """处理内核发来的请求，直到连接关闭。阻塞当前线程。"""
        assert self._sock is not None
        self._executor = ThreadPoolExecutor(max_workers=self.max_in_flight,
                                            thread_name_prefix="agentkit-plugin")
        try:
            while True:
                frame = read_frame(self._sock)
                if frame is None:
                    break
                if frame.kind is Kind.REQUEST:
                    self._executor.submit(self._handle, frame)
                elif frame.kind is Kind.CANCEL:
                    ctx = self._active.get(frame.id)
                    if ctx is not None:
                        ctx.mark_cancelled()
        finally:
            self._executor.shutdown(wait=True)

    def _handle(self, env: Envelope) -> None:
        assert self._sock is not None
        payload = env.payload or {}
        ctx = CallContext(env.trace_id, payload.get("run_id") or "", payload.get("idempotency_key") or "",
                          roles=payload.get("roles") or [])
        self._active[env.id] = ctx
        try:
            reply = self._dispatch(env, ctx)
        except Exception as e:  # noqa: BLE001
            reply = Envelope.failure(env.id, env.trace_id, "plugin_error", repr(e))
        finally:
            self._active.pop(env.id, None)
        with self._write_lock:
            try:
                write_frame(self._sock, reply)
            except OSError:
                pass  # 连接已关闭

    def _rebuild_history(self, env: Envelope) -> LlmRequest:
        """增量历史传输：带 history_base 时 messages 只是基准之后的新增后缀，
        用缓存重建全量再交给模型层（业务实现零感知）。定义性全量发送建立基准；
        缓存未命中抛 history_miss，内核会全量重发。"""
        payload = env.payload or {}
        sent = LlmRequest.from_dict(payload)
        base = payload.get("history_base")
        if not isinstance(base, dict) or not base.get("id"):
            return sent
        bid = str(base.get("id"))
        count = int(base.get("count") or 0)
        defining = bool(base.get("defining"))
        with self._history_lock:
            cached = self._history.get(bid)
            if defining:
                full = sent.messages  # 定义性全量：messages 即基准
            elif cached is not None and len(cached) == count:
                full = list(cached) + sent.messages
            else:
                raise RuntimeError("history_miss: unknown history base %s" % bid)
            self._history[bid] = full
            self._history.move_to_end(bid)
            while len(self._history) > 8:
                self._history.popitem(last=False)
        return LlmRequest(messages=full, tools=sent.tools)

    def _dispatch(self, env: Envelope, ctx: CallContext) -> Envelope:
        payload = env.payload or {}
        if env.slot == "llm" and env.method == "complete" and self.llm is not None:
            request = self._rebuild_history(env)
            if self.llm.streaming():
                assert self._sock is not None
                seq = [0]
                deltas = _LiveDeltaEmitter(self, env.id, seq, self._write_lock, self._sock)
                resp = self.llm.complete_stream(ctx, request, deltas)
            else:
                resp = self.llm.complete(ctx, request)
            return Envelope.response(env.id, env.trace_id, resp.to_dict())
        if env.slot == "permission" and env.method == "check" and self.permission is not None:
            v = self.permission.check(ctx,
                payload.get("tool") or "", payload.get("side_effect") or "read",
                payload.get("args"))
            return Envelope.response(env.id, env.trace_id,
                {"decision": v.decision, "reason": v.reason})
        if env.slot == "hooks" and env.method == "on_run":
            for h in self.hooks:
                r = h.on_run(ctx, payload.get("phase") or "", payload.get("input") or "",
                             payload.get("status") or "", int(payload.get("steps") or 0),
                             payload.get("answer_preview") or "")
                if r and payload.get("phase") == "before":
                    return Envelope.response(env.id, env.trace_id, {"intercept": str(r)})
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "hooks" and env.method == "on_llm":
            for h in self.hooks:
                r = h.on_llm(ctx, payload.get("phase") or "",
                             payload.get("messages"), payload.get("tools"),
                             payload.get("response_preview") or "")
                if isinstance(r, str) and payload.get("phase") == "before":
                    return Envelope.response(env.id, env.trace_id, {"intercept": r})
                if isinstance(r, dict) and payload.get("phase") == "before":
                    return Envelope.response(env.id, env.trace_id, r)
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "hooks" and env.method == "on_tool":
            for h in self.hooks:
                r = h.on_tool(ctx, payload.get("phase") or "", payload.get("tool") or "",
                    payload.get("call_id") or "", payload.get("arguments"),
                    payload.get("content_preview") or "", bool(payload.get("is_error")))
                if r and payload.get("phase") == "before":
                    return Envelope.response(env.id, env.trace_id, {"intercept": str(r)})
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "tools" and env.method == "invoke":
            tool = self.tools.get(payload.get("name") or "")
            if tool is None:
                return Envelope.failure(env.id, env.trace_id, "unknown_tool",
                                        "no such tool: %s" % payload.get("name"))
            result = tool.invoke(ctx, payload.get("arguments"))
            return Envelope.response(env.id, env.trace_id,
                                     {"content": result.content, "is_error": result.is_error})
        return Envelope.failure(env.id, env.trace_id, "unsupported", "%s.%s" % (env.slot, env.method))

    def close(self) -> None:
        if self._sock is not None:
            try:
                self._sock.close()
            except OSError:
                pass
            self._sock = None
        if self._executor is not None:
            self._executor.shutdown(wait=False)
