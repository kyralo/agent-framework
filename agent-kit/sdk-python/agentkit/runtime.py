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

    def _send(self, payload: dict) -> None:
        payload = {"seq": self._seq[0], **payload}
        self._seq[0] += 1
        env = Envelope.event(self._request_id, "llm.delta", payload)
        with self._lock:
            write_frame(self._sock, env)

    def text(self, delta: str) -> None:
        self._send({"text": delta})

    def reasoning(self, delta: str) -> None:
        self._send({"reasoning": delta})

    def tool_call(self, delta) -> None:
        self._send({"tool_call": delta.to_dict()})


class PluginRuntime:
    def __init__(self, name: str,
                 llm: Optional[LlmProvider] = None,
                 tools: Optional[List[Tool]] = None,
                 permission: Optional["PermissionPolicy"] = None,
                 hooks: Optional[List["Hook"]] = None,
                 context: Optional[ContextAssembler] = None,
                 planner: Optional[Planner] = None,
                 tracer: Optional[Tracer] = None,
                 evaluator: Optional[Evaluator] = None,
                 memory: Optional[MemoryStore] = None,
                 sandbox: Optional[Sandbox] = None,
                 state_store: Optional[StateStore] = None,
                 guardrail: Optional["Guardrail"] = None,
                 version: str = "0.0.0",
                 max_in_flight: int = 16):
        if (llm is None and not tools and permission is None and not hooks
                and context is None and planner is None and tracer is None
                and evaluator is None and guardrail is None and memory is None
                and sandbox is None and state_store is None):
            raise ValueError("nothing to register: set llm, tools, permission, hooks or any slot extension")
        self.name = name
        self.version = version
        self.llm = llm
        self.permission = permission
        self.hooks = hooks or []
        self.context = context
        self.planner = planner
        self.tracer = tracer
        self.evaluator = evaluator
        self.guardrail = guardrail
        self.memory = memory
        self.sandbox = sandbox
        self.state_store = state_store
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

    def connect(self, host: str, port: int, token: Optional[str] = None, retry_for_s: float = 5.0,
                tls: bool = False, tls_insecure: bool = False) -> None:
        deadline = time.monotonic() + retry_for_s
        while True:
            try:
                sock = socket.create_connection((host, port), timeout=1.0)
                sock.settimeout(None)
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                if tls:
                    import ssl as _ssl
                    ctx = _ssl.create_default_context()
                    if tls_insecure:
                        ctx.check_hostname = False
                        ctx.verify_mode = _ssl.CERT_NONE
                    sock = ctx.wrap_socket(sock, server_hostname=host)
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
        if self.context:
            implements.append({"slot": "context", "mode": "replace"})
        if self.planner:
            implements.append({"slot": "planner", "mode": "replace"})
        if self.tracer:
            implements.append({"slot": "tracer", "mode": "replace"})
        if self.evaluator:
            implements.append({"slot": "evals", "mode": "replace"})
        if self.guardrail is not None:
            implements.append({"slot": "guardrails", "mode": "add"})
        if self.memory:
            implements.append({"slot": "memory", "mode": "replace"})
        if self.sandbox:
            implements.append({"slot": "sandbox", "mode": "replace"})
        if self.state_store:
            implements.append({"slot": "state_store", "mode": "replace"})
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
                "heartbeat": True,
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
                sock = self._sock
                if sock is None:
                    break  # close() 已释放连接
                frame = read_frame(sock)
                if frame is None:
                    break
                if frame.kind is Kind.REQUEST:
                    self._executor.submit(self._handle, sock, frame)
                elif frame.kind is Kind.CANCEL:
                    ctx = self._active.get(frame.id)
                    if ctx is not None:
                        ctx.mark_cancelled()
                elif frame.kind is Kind.PING:
                    # 心跳应答：与业务响应共用写锁，保证帧边界不交错。
                    with self._write_lock:
                        try:
                            write_frame(sock, Envelope.pong(frame.id))
                        except OSError:
                            pass  # 连接已关闭
        finally:
            self._executor.shutdown(wait=True)

    def _handle(self, sock: socket.socket, env: Envelope) -> None:
        # 请求与它所属的连接绑定：重连后旧请求的响应/增量只写旧 socket（已关闭则丢弃），
        # 不能写到新连接上（会把迟到帧插进新握手的帧流）。
        payload = env.payload or {}
        ctx = CallContext(env.trace_id, payload.get("run_id") or "", payload.get("idempotency_key") or "",
                          roles=payload.get("roles") or [])
        self._active[env.id] = ctx
        try:
            reply = self._dispatch(env, ctx, sock)
        except Exception as e:  # noqa: BLE001
            reply = Envelope.failure(env.id, env.trace_id, "plugin_error", repr(e))
        finally:
            self._active.pop(env.id, None)
        with self._write_lock:
            try:
                write_frame(sock, reply)
            except OSError:
                pass  # 连接已关闭

    def _rebuild_messages(self, payload, sent):
        """增量历史传输的公共重建：带 history_base 时 sent 只是基准之后的新增后缀，
        用缓存拼出全量。定义性全量发送建立基准；缓存未命中抛 history_miss，
        内核会全量重发。llm 与 context 共用同一套缓存键（内核已按槽位命名空间隔离）。"""
        base = payload.get("history_base")
        if not isinstance(base, dict) or not base.get("id"):
            return sent
        bid = str(base.get("id"))
        count = int(base.get("count") or 0)
        defining = bool(base.get("defining"))
        with self._history_lock:
            cached = self._history.get(bid)
            if defining:
                full = list(sent)  # 定义性全量：messages 即基准
            elif cached is not None and len(cached) == count:
                full = list(cached) + list(sent)
            else:
                raise RuntimeError("history_miss: unknown history base %s" % bid)
            self._history[bid] = full
            self._history.move_to_end(bid)
            while len(self._history) > 8:
                self._history.popitem(last=False)
        return full

    def _rebuild_history(self, env: Envelope) -> LlmRequest:
        """llm 的增量历史：重建 messages 后保留 tools/status_bar/params/response_format。"""
        payload = env.payload or {}
        sent = LlmRequest.from_dict(payload)
        full = self._rebuild_messages(payload, sent.messages)
        # status_bar/params/response_format 不进历史缓存：它们是每步独立字段，重建时原样带上。
        return LlmRequest(messages=full, tools=sent.tools, status_bar=sent.status_bar,
                          params=sent.params, response_format=sent.response_format)

    def _dispatch(self, env: Envelope, ctx: CallContext,
                  sock: Optional[socket.socket] = None) -> Envelope:
        if sock is None:
            sock = self._sock
        payload = env.payload or {}
        # 内核在请求帧上带绝对 deadline_ms：已过期的请求直接拒绝，不再开始工作
        # （内核只能在超时后发 cancel，插件侧自主检查能把无效工作挡在入口）。
        if env.deadline_ms is not None and int(time.time() * 1000) > env.deadline_ms:
            return Envelope.failure(env.id, env.trace_id, "deadline_exceeded",
                                    "request deadline passed before dispatch")

        if env.slot == "llm" and env.method == "complete" and self.llm is not None:
            request = self._rebuild_history(env)
            if self.llm.streaming():
                assert sock is not None
                seq = [0]
                deltas = _LiveDeltaEmitter(self, env.id, seq, self._write_lock, sock)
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
        if env.slot == "hooks" and env.method == "on_context":
            for h in self.hooks:
                r = h.on_context(ctx, payload.get("messages"), payload.get("tools"),
                                 payload.get("status_bar"))
                if isinstance(r, str) and payload.get("phase") == "before":
                    return Envelope.response(env.id, env.trace_id, {"intercept": r})
                if isinstance(r, dict) and "messages" in r:
                    return Envelope.response(env.id, env.trace_id, r)
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "hooks" and env.method == "on_memory_write":
            for h in self.hooks:
                r = h.on_memory_write(ctx, payload.get("source") or "",
                                      payload.get("key") or "", payload.get("value") or "")
                if r:
                    return Envelope.response(env.id, env.trace_id, {"intercept": str(r)})
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "hooks" and env.method == "on_memory_read":
            results = payload.get("results") or []
            for h in self.hooks:
                filtered = h.on_memory_read(ctx, payload.get("query") or "", results)
                if filtered is not None:
                    results = filtered
            return Envelope.response(env.id, env.trace_id, {"results": results})
        if env.slot == "hooks" and env.method == "on_suspend":
            for h in self.hooks:
                h.on_suspend(ctx, payload.get("reason") or "")
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "hooks" and env.method == "on_resume":
            for h in self.hooks:
                h.on_resume(ctx, bool(payload.get("approved")))
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "context" and env.method == "assemble":
            history = self._rebuild_messages(payload, payload.get("messages") or [])
            msgs = self.context.assemble(
                payload.get("system"), history,
                payload.get("memory_notes") or [], int(payload.get("budget_chars") or 0))
            return Envelope.response(env.id, env.trace_id, {"messages": msgs})
        if env.slot == "planner" and env.method == "plan":
            return Envelope.response(env.id, env.trace_id, {"steps": self.planner.plan(payload.get("goal") or "")})
        if env.slot == "tracer" and env.method == "span":
            self.tracer.span(ctx, payload.get("name") or "", payload.get("detail") or "")
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "guardrails" and env.method == "check" and self.guardrail is not None:
            r = self.guardrail.check(ctx, payload.get("stage") or "", payload.get("payload") or {})
            verdict = r.get("verdict") if isinstance(r, dict) else None
            if verdict not in ("allow", "block"):
                return Envelope.failure(env.id, env.trace_id, "bad_verdict",
                                        "guardrail must return {verdict: allow|block}")
            return Envelope.response(env.id, env.trace_id,
                {"verdict": verdict, "reason": r.get("reason", "")})
        if env.slot == "evals" and env.method == "evaluate":
            r = self.evaluator.evaluate(payload.get("expected") or "", payload.get("actual") or "")
            return Envelope.response(env.id, env.trace_id, {"passed": bool(r.get("passed")), "detail": r.get("detail", "")})
        if env.slot == "memory" and env.method == "remember":
            self.memory.remember(payload.get("key") or "", payload.get("value") or "")
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "memory" and env.method == "recall":
            return Envelope.response(env.id, env.trace_id, {"notes": self.memory.recall(payload.get("query") or "")})
        if env.slot == "sandbox" and env.method == "exec":
            out = self.sandbox.exec(payload.get("command") or "")
            return Envelope.response(env.id, env.trace_id,
                                     {"stdout": out.get("stdout", ""), "stderr": out.get("stderr", ""),
                                      "exit_code": int(out.get("exit_code", -1))})
        if env.slot == "state_store" and env.method == "save_run":
            self.state_store.save_run(payload.get("state") or {})
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "state_store" and env.method == "load_run":
            state = self.state_store.load_run(payload.get("run_id") or "")
            resp = {}
            if state is not None:
                resp["state"] = state
            return Envelope.response(env.id, env.trace_id, resp)
        if env.slot == "state_store" and env.method == "save_scratch":
            self.state_store.save_scratch(payload.get("session_id") or "", payload.get("scratch") or {})
            return Envelope.response(env.id, env.trace_id, {"ok": True})
        if env.slot == "state_store" and env.method == "load_scratch":
            scratch = self.state_store.load_scratch(payload.get("session_id") or "")
            resp = {}
            if scratch is not None:
                resp["scratch"] = scratch
            return Envelope.response(env.id, env.trace_id, resp)
        if env.slot == "tools" and env.method == "invoke":
            tool = self.tools.get(payload.get("name") or "")
            if tool is None:
                return Envelope.failure(env.id, env.trace_id, "unknown_tool",
                                        "no such tool: %s" % payload.get("name"))
            result = tool.invoke(ctx, payload.get("arguments"))
            return Envelope.response(env.id, env.trace_id, result.to_dict())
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
