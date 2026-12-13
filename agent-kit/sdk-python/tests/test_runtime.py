"""PluginRuntime 的管线行为测试：握手能力上报、并发执行、取消传播、流式增量。"""
from __future__ import annotations

import socket
import threading
import time
import unittest

from agentkit.models import CallContext, LlmRequest, LlmResponse, Message, Role, ToolResult, ToolSpec, Usage
from agentkit.protocol import Envelope, Kind, read_frame, write_frame
from agentkit.runtime import PluginRuntime
from agentkit.spi import DeltaEmitter, LlmProvider, Tool


class FakeBase:
    """进程内假基座：接受一条连接，完成 hello/ack（全部接受），把 socket 交给测试逻辑。"""

    def __init__(self):
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(1)
        self.port = self.listener.getsockname()[1]
        self.hello = {}
        self.done = threading.Event()
        self.failure = None
        self._thread = None

    def start(self, body):
        def run():
            try:
                conn, _ = self.listener.accept()
                conn.settimeout(15)
                conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                hs = read_frame(conn)
                self.hello.update(hs.payload or {})
                ack = Envelope.hello_ack(hs.id, {
                    "accepted": [{"slot": "*", "mode": "add"}],
                    "rejected": [],
                    "capabilities": {"multiplex": True, "cancel": True, "streaming": True},
                    "max_in_flight": 16,
                })
                write_frame(conn, ack)
                body(conn)
            except Exception as e:  # noqa: BLE001
                self.failure = e
            finally:
                self.done.set()

        self._thread = threading.Thread(target=run, daemon=True)
        self._thread.start()

    def join(self, timeout=6.0):
        ok = self.done.wait(timeout)
        if self.failure is not None:
            raise self.failure
        return ok


def spec(name):
    return ToolSpec(name=name, parameters={"type": "object"}, timeout_ms=30000)


def request_frame(id_, slot, method, payload):
    return Envelope(id=id_, kind=Kind.REQUEST, slot=slot, method=method, trace_id="t", payload=payload)


class HandshakeTest(unittest.TestCase):
    def test_declares_capabilities_and_implements(self):
        base = FakeBase()
        base.start(lambda conn: None)
        llm = DemoLlmStreaming()
        plugin = PluginRuntime("t", llm=llm, tools=[FakeTool("x")], max_in_flight=16)
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        try:
            self.assertTrue(base.hello["capabilities"]["multiplex"])
            self.assertTrue(base.hello["capabilities"]["cancel"])
            self.assertTrue(base.hello["capabilities"]["streaming"])
            self.assertEqual(base.hello["max_in_flight"], 16)
            self.assertEqual(base.hello["plugin"], "t")
            slots = [i["slot"] for i in base.hello["implements"]]
            self.assertEqual(slots, ["llm", "tools"])
            tool_names = [t["name"] for i in base.hello["implements"] if i["slot"] == "tools" for t in i["tools"]]
            self.assertEqual(tool_names, ["x"])
        finally:
            plugin.close()
            base.join()


class HeartbeatTest(unittest.TestCase):
    def test_declares_heartbeat_and_answers_ping_with_pong(self):
        base = FakeBase()
        got = {}

        def body(conn):
            write_frame(conn, Envelope(id="hb1", kind=Kind.PING))
            reply = read_frame(conn)
            got["kind"] = reply.kind
            got["id"] = reply.id

        base.start(body)
        plugin = PluginRuntime("t", llm=DemoLlmStreaming())
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        t = threading.Thread(target=plugin.serve, daemon=True)
        t.start()
        try:
            self.assertTrue(base.hello["capabilities"]["heartbeat"])
            self.assertTrue(base.join(), "假基座应收到 pong")
            self.assertIs(got["kind"], Kind.PONG)
            self.assertEqual(got["id"], "hb1")
        finally:
            plugin.close()
            base.join()


class LlmProtocolFieldsTest(unittest.TestCase):
    def test_status_bar_reaches_llm_and_total_tokens_returns(self):
        class RecordingLlm(LlmProvider):
            def __init__(self):
                self.request = None

            def name(self):
                return "rec"

            def complete(self, ctx, request):
                self.request = request
                return LlmResponse(
                    Message.assistant("ok"),
                    total_tokens=7,
                    usage=Usage(prompt_tokens=4, completion_tokens=3, total_tokens=7, cached_tokens=1),
                    finish_reason="stop",
                    structured={"name": "ok"},
                )

        base = FakeBase()
        reply = {}

        def body(conn):
            payload = {
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [],
                "status_bar": "<agent_status>steps: 1</agent_status>",
                "params": {"temperature": 0.2, "max_tokens": 64},
                "response_format": {"name": "ticket", "schema": {"type": "object"}, "strict": True},
            }
            write_frame(conn, request_frame("q1", "llm", "complete", payload))
            reply["env"] = read_frame(conn)

        base.start(body)
        llm = RecordingLlm()
        plugin = PluginRuntime("t", llm=llm)
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        t = threading.Thread(target=plugin.serve, daemon=True)
        t.start()
        try:
            self.assertTrue(base.join())
            self.assertEqual(llm.request.status_bar, "<agent_status>steps: 1</agent_status>")
            self.assertEqual(llm.request.params.temperature, 0.2)
            self.assertEqual(llm.request.params.max_tokens, 64)
            self.assertEqual(llm.request.response_format.name, "ticket")
            self.assertEqual(reply["env"].payload["message"]["content"], "ok")
            self.assertEqual(reply["env"].payload["total_tokens"], 7)
            self.assertEqual(reply["env"].payload["usage"]["prompt_tokens"], 4)
            self.assertEqual(reply["env"].payload["finish_reason"], "stop")
            self.assertEqual(reply["env"].payload["structured"], {"name": "ok"})
        finally:
            plugin.close()


class ConcurrencyTest(unittest.TestCase):
    def test_requests_execute_concurrently(self):
        lock = threading.Lock()
        state = {"in_flight": 0, "peak": 0}

        class Slow(Tool):
            def spec(self):
                return spec("slow")

            def invoke(self, ctx, args):
                with lock:
                    state["in_flight"] += 1
                    state["peak"] = max(state["peak"], state["in_flight"])
                time.sleep(0.3)
                with lock:
                    state["in_flight"] -= 1
                return ToolResult.ok("done")

        base = FakeBase()

        def body(conn):
            write_frame(conn, request_frame("q1", "tools", "invoke", {"name": "slow"}))
            write_frame(conn, request_frame("q2", "tools", "invoke", {"name": "slow"}))
            replies = {}
            while len(replies) < 2:
                env = read_frame(conn)
                if env.kind is Kind.RESPONSE:
                    replies[env.id] = env
            base.join_ok = len(replies) == 2

        base.start(body)
        plugin = PluginRuntime("t", tools=[Slow()])
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        t = threading.Thread(target=plugin.serve, daemon=True)
        t.start()
        try:
            self.assertTrue(base.join(), "两个请求都应有响应")
            self.assertEqual(state["peak"], 2, "300ms 的慢工具应并发执行，而不是排队")
        finally:
            plugin.close()


class CancelTest(unittest.TestCase):
    def test_cancel_frame_marks_the_call_context(self):
        observed = []

        class Polling(Tool):
            def spec(self):
                return spec("poll")

            def invoke(self, ctx, args):
                deadline = time.monotonic() + 5
                while not ctx.cancelled() and time.monotonic() < deadline:
                    time.sleep(0.01)
                observed.append(ctx.cancelled())
                return ToolResult.ok("cancelled=%s" % ctx.cancelled())

        base = FakeBase()

        def body(conn):
            write_frame(conn, request_frame("q1", "tools", "invoke", {"name": "poll"}))
            time.sleep(0.15)
            write_frame(conn, Envelope.cancel("q1"))
            read_frame(conn)

        base.start(body)
        plugin = PluginRuntime("t", tools=[Polling()])
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        t = threading.Thread(target=plugin.serve, daemon=True)
        t.start()
        try:
            self.assertTrue(base.join(), "应收到最终响应")
            self.assertEqual(observed, [True], "工具应观察到取消标志")
        finally:
            plugin.close()


class DemoLlmStreaming(LlmProvider):
    def name(self):
        return "t"

    def streaming(self):
        return True

    def complete(self, ctx, request):
        return LlmResponse(Message.assistant("final"))

    def complete_stream(self, ctx, request, deltas: DeltaEmitter):
        deltas.text("alpha")
        deltas.text("beta")
        return self.complete(ctx, request)


class FakeTool(Tool):
    def __init__(self, name):
        self._name = name

    def spec(self):
        return spec(self._name)

    def invoke(self, ctx, args):
        return ToolResult.ok("x")


class StreamingTest(unittest.TestCase):
    def test_deltas_arrive_before_the_response(self):
        base = FakeBase()
        frames = []

        def body(conn):
            payload = {"messages": [{"role": "user", "content": "hi"}], "tools": []}
            write_frame(conn, request_frame("q1", "llm", "complete", payload))
            for _ in range(3):
                frames.append(read_frame(conn))

        base.start(body)
        plugin = PluginRuntime("t", llm=DemoLlmStreaming())
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        t = threading.Thread(target=plugin.serve, daemon=True)
        t.start()
        try:
            self.assertTrue(base.join())
            self.assertEqual(len(frames), 3, "两条增量 + 一条响应")
            self.assertIs(frames[0].kind, Kind.EVENT)
            self.assertEqual(frames[0].method, "llm.delta")
            self.assertEqual(frames[0].id, "q1")
            self.assertEqual(frames[0].payload, {"seq": 0, "text": "alpha"})
            self.assertEqual(frames[1].payload, {"seq": 1, "text": "beta"})
            self.assertIs(frames[2].kind, Kind.RESPONSE)
            self.assertEqual(frames[2].payload["message"]["content"], "final")
        finally:
            plugin.close()


class UnknownToolTest(unittest.TestCase):
    def test_unknown_tool_is_an_error_response(self):
        base = FakeBase()
        reply = {}

        def body(conn):
            write_frame(conn, request_frame("q1", "tools", "invoke", {"name": "ghost"}))
            env = read_frame(conn)
            reply["code"] = env.error.code if env.error else None

        base.start(body)
        plugin = PluginRuntime("t", tools=[FakeTool("real")])
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        t = threading.Thread(target=plugin.serve, daemon=True)
        t.start()
        try:
            self.assertTrue(base.join())
            self.assertEqual(reply["code"], "unknown_tool")
        finally:
            plugin.close()


if __name__ == "__main__":
    unittest.main()


class IncrementalHistoryTest(unittest.TestCase):
    def test_rebuilds_suffix_on_top_of_the_base_and_reports_misses(self):
        provider_saw = []

        class Recorder(LlmProvider):
            def name(self):
                return "t"

            def complete(self, ctx, request):
                provider_saw.append(list(request.messages))
                return LlmResponse(Message.assistant("ok"))

        base = FakeBase()

        def body(conn):
            full = {
                "history_base": {"id": "h1", "count": 3, "defining": True},
                "messages": [
                    {"role": "system", "content": "sys"},
                    {"role": "user", "content": "go"},
                    {"role": "assistant", "content": "hi"},
                ],
                "tools": [],
            }
            write_frame(conn, request_frame("q1", "llm", "complete", full))
            read_frame(conn)  # 内核对 llm 是串行调用：逐个请求-响应
            incr = {
                "history_base": {"id": "h1", "count": 3},
                "messages": [{"role": "tool", "content": "tool said", "tool_call_id": "c1"}],
                "tools": [],
            }
            write_frame(conn, request_frame("q2", "llm", "complete", incr))
            read_frame(conn)
            miss = {
                "history_base": {"id": "hX", "count": 3},
                "messages": [{"role": "user", "content": "new"}],
                "tools": [],
            }
            write_frame(conn, request_frame("q3", "llm", "complete", miss))
            read_frame(conn)

        base.start(body)
        plugin = PluginRuntime("t", llm=Recorder())
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        t = threading.Thread(target=plugin.serve, daemon=True)
        t.start()
        try:
            self.assertTrue(base.join(), "三次调用都应有响应")
            self.assertEqual(len(provider_saw), 2, "history_miss 不应到达模型层")
            self.assertEqual(len(provider_saw[0]), 3, "定义性全量原样到达")
            self.assertEqual(len(provider_saw[1]), 4, "增量后缀拼在缓存基准之后")
            self.assertIs(provider_saw[1][3].role, Role.TOOL)
        finally:
            plugin.close()


class ContextIncrementalHistoryTest(unittest.TestCase):
    def test_context_slot_rebuilds_suffix_on_top_of_base(self):
        from agentkit.spi import ContextAssembler

        seen = []

        class Ctx(ContextAssembler):
            def assemble(self, system, history, memory_notes, budget_chars):
                seen.append(list(history))
                return list(history)

        base = FakeBase()

        def body(conn):
            frames = [
                {
                    "history_base": {"id": "ctx:h1", "count": 2, "defining": True},
                    "messages": [
                        {"role": "system", "content": "sys"},
                        {"role": "user", "content": "go"},
                    ],
                    "memory_notes": [],
                    "budget_chars": 1000,
                },
                {
                    "history_base": {"id": "ctx:h1", "count": 2},
                    "messages": [{"role": "assistant", "content": "step1"}],
                    "memory_notes": [],
                    "budget_chars": 1000,
                },
                {
                    "history_base": {"id": "ctx:h1", "count": 3},
                    "messages": [{"role": "user", "content": "next"}],
                    "memory_notes": [],
                    "budget_chars": 1000,
                },
            ]
            for i, payload in enumerate(frames):
                write_frame(conn, request_frame("c%d" % i, "context", "assemble", payload))
                read_frame(conn)

        base.start(body)
        plugin = PluginRuntime("t", context=Ctx())
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        threading.Thread(target=plugin.serve, daemon=True).start()
        try:
            self.assertTrue(base.join(), "三次 context.assemble 都应有响应")
            self.assertEqual([len(h) for h in seen], [2, 3, 4],
                             "定义性全量 + 两次后缀应重建为 2/3/4 条")
            self.assertEqual(seen[2][-1]["content"], "next")
        finally:
            plugin.close()


class PermissionHookPipelineTest(unittest.TestCase):
    """permission/hooks 经管线接通:dispatch 分支的线上形状。"""

    def test_permission_check_dispatch(self):
        from agentkit.spi import PermissionPolicy, Verdict

        class DenyDangerous(PermissionPolicy):
            def check(self, ctx, tool, side_effect, arguments):
                if side_effect == "dangerous":
                    return Verdict.deny("too risky")
                return Verdict.allow()

        policy = DenyDangerous()
        plugin = PluginRuntime("t", permission=policy)
        # 直接调 dispatch 验证线上形状(不经 socket)
        from agentkit.protocol import Envelope
        env = request_frame("q1", "permission", "check",
            {"tool": "nuke", "side_effect": "dangerous", "args": {}})
        reply = plugin._dispatch(env, CallContext("t", "r", ""))
        self.assertEqual(reply.payload["decision"], "deny")
        self.assertEqual(reply.payload["reason"], "too risky")

    def test_hook_before_intercept_and_after_pass(self):
        from agentkit.spi import Hook

        seen = []

        class Auditor(Hook):
            def on_tool(self, ctx, phase, tool, call_id, arguments=None, result_preview="", is_error=False):
                seen.append((phase, tool))
                if phase == "before" and tool == "forbidden":
                    return "blocked by auditor"
                return None

        plugin = PluginRuntime("t", hooks=[Auditor()])
        # before 拦截
        env = request_frame("q1", "hooks", "on_tool",
            {"phase": "before", "tool": "forbidden", "call_id": "c1"})
        reply = plugin._dispatch(env, CallContext("t", "r", ""))
        self.assertEqual(reply.payload.get("intercept"), "blocked by auditor")
        # after 放行
        env2 = request_frame("q2", "hooks", "on_tool",
            {"phase": "after", "tool": "ok_tool", "call_id": "c2", "is_error": False})
        reply2 = plugin._dispatch(env2, CallContext("t", "r", ""))
        self.assertEqual(reply2.payload.get("ok"), True)
        self.assertEqual(seen, [("before", "forbidden"), ("after", "ok_tool")])

    def test_hook_context_memory_suspend_dispatch(self):
        """context/memory/suspend 三类挂点的线上形状(与内核 RemoteHook 转发对齐)。"""
        from agentkit.spi import Hook

        calls = []

        class FullHook(Hook):
            def on_tool(self, ctx, phase, tool, call_id, arguments=None,
                        result_preview="", is_error=False):
                return None

            def on_context(self, ctx, messages=None, tools=None, status_bar=None):
                calls.append("context")
                # 只回 messages:内核按 merge 语义保留 tools/status_bar
                return {"messages": [{"role": "system", "content": "[CTX]"}]}

            def on_memory_write(self, ctx, source="", key="", value=""):
                calls.append(f"memory_write:{source}")
                return "privacy" if source == "model" else None

            def on_memory_read(self, ctx, query="", results=None):
                calls.append("memory_read")
                return [r for r in (results or []) if "secret" not in r]

            def on_suspend(self, ctx, reason=""):
                calls.append("suspend")

            def on_resume(self, ctx, approved=False):
                calls.append("resume")

        plugin = PluginRuntime("t", hooks=[FullHook()])
        env1 = request_frame("q1", "hooks", "on_context",
                             {"phase": "before", "messages": [{"role": "user", "content": "hi"}],
                              "tools": [{"name": "x"}], "status_bar": "sb"})
        r1 = plugin._dispatch(env1, CallContext("t", "r", ""))
        self.assertEqual(r1.payload["messages"][0]["content"], "[CTX]")

        env2 = request_frame("q2", "hooks", "on_memory_write",
                             {"source": "model", "key": "email", "value": "a@b.c"})
        r2 = plugin._dispatch(env2, CallContext("t", "r", ""))
        self.assertEqual(r2.payload["intercept"], "privacy")

        env3 = request_frame("q3", "hooks", "on_memory_write",
                             {"source": "engine", "key": "k", "value": "v"})
        r3 = plugin._dispatch(env3, CallContext("t", "r", ""))
        self.assertTrue(r3.payload["ok"])

        env4 = request_frame("q4", "hooks", "on_memory_read",
                             {"query": "q", "results": ["ok line", "secret line"]})
        r4 = plugin._dispatch(env4, CallContext("t", "r", ""))
        self.assertEqual(r4.payload["results"], ["ok line"])

        env5 = request_frame("q5", "hooks", "on_suspend", {"reason": "approval"})
        r5 = plugin._dispatch(env5, CallContext("t", "r", ""))
        self.assertTrue(r5.payload["ok"])

        env6 = request_frame("q6", "hooks", "on_resume", {"approved": True})
        r6 = plugin._dispatch(env6, CallContext("t", "r", ""))
        self.assertTrue(r6.payload["ok"])

        self.assertIn("memory_write:model", calls)
        self.assertIn("memory_write:engine", calls)
        self.assertIn("suspend", calls)
        self.assertIn("resume", calls)

    def test_seven_slot_extensions_register_and_dispatch(self):
        """七槽位扩展:握手 implements + dispatch 线上形状。"""
        from agentkit.spi import (
            ContextAssembler, Evaluator, MemoryStore, Planner, Sandbox, StateStore, Tracer,
        )

        calls = []

        class Ctx(ContextAssembler):
            def assemble(self, system, history, memory_notes, budget_chars):
                calls.append("context")
                return [{"role": "system", "content": "[CTX]"}] + list(history or [])

        class P(Planner):
            def plan(self, goal):
                calls.append("planner")
                return ["step one", "step two"]

        class T(Tracer):
            def span(self, ctx, name, detail):
                calls.append(f"tracer:{name}")

        class E(Evaluator):
            def evaluate(self, expected, actual):
                calls.append("evals")
                return {"passed": expected == actual, "detail": "match"}

        class M(MemoryStore):
            def remember(self, key, value):
                calls.append(f"memory:{key}")

            def recall(self, query):
                calls.append("recall")
                return ["a@b.c"]

        class S(Sandbox):
            def exec(self, command):
                calls.append("sandbox")
                return {"stdout": "hi\n", "stderr": "", "exit_code": 0}

        class ST(StateStore):
            def save_run(self, state):
                calls.append("save_run")

            def load_run(self, run_id):
                calls.append("load_run")
                return {"run_id": run_id}

            def save_scratch(self, session_id, scratch):
                calls.append("save_scratch")

            def load_scratch(self, session_id):
                return {"ns": {"k": "v"}}

        plugin = PluginRuntime("t", planner=P(), tracer=T(), evaluator=E(),
                               memory=M(), sandbox=S(), context=Ctx(), state_store=ST())
        ctx = CallContext("t", "r", "")
        r1 = plugin._dispatch(request_frame("q1", "planner", "plan", {"goal": "build"}), ctx)
        self.assertEqual(r1.payload["steps"], ["step one", "step two"])
        r2 = plugin._dispatch(request_frame("q2", "memory", "recall", {"query": "email"}), ctx)
        self.assertEqual(r2.payload["notes"], ["a@b.c"])
        r3 = plugin._dispatch(request_frame("q3", "evals", "evaluate", {"expected": "x", "actual": "x"}), ctx)
        self.assertTrue(r3.payload["passed"])
        r4 = plugin._dispatch(request_frame("q4", "sandbox", "exec", {"command": "echo hi"}), ctx)
        self.assertEqual(r4.payload["stdout"], "hi\n")
        r5 = plugin._dispatch(request_frame("q5", "context", "assemble",
                                            {"system": None, "messages": [{"role": "user", "content": "hi"}],
                                             "memory_notes": [], "budget_chars": 100}), ctx)
        self.assertEqual(r5.payload["messages"][0]["content"], "[CTX]")
        r6 = plugin._dispatch(request_frame("q6", "state_store", "load_run", {"run_id": "r-1"}), ctx)
        self.assertEqual(r6.payload["state"]["run_id"], "r-1")
        r7 = plugin._dispatch(request_frame("q7", "state_store", "save_run", {"state": {"run_id": "r-1"}}), ctx)
        self.assertTrue(r7.payload["ok"])
        r8 = plugin._dispatch(request_frame("q8", "tracer", "span", {"name": "llm", "detail": "d"}), ctx)
        self.assertTrue(r8.payload["ok"])
        self.assertEqual(calls[:4], ["planner", "recall", "evals", "sandbox"])
        self.assertIn("tracer:llm", calls)

    def test_expired_deadline_is_rejected_before_dispatch(self):
        """内核请求帧带绝对 deadline_ms：已过期时插件直接拒绝，不开始工作。"""
        from agentkit.spi import Hook

        class H(Hook):
            def on_tool(self, ctx, phase, tool, call_id, arguments=None,
                        result_preview="", is_error=False):
                raise AssertionError("expired request must not reach dispatch logic")

        plugin = PluginRuntime("t", hooks=[H()])
        env = request_frame("q1", "hooks", "on_tool",
                            {"phase": "before", "tool": "x", "call_id": "c"})
        env.deadline_ms = 1  # 1970 年，必然过期
        reply = plugin._dispatch(env, CallContext("t", "r", ""))
        self.assertEqual(reply.error.code, "deadline_exceeded")


class GuardrailTest(unittest.TestCase):
    def test_guardrail_handshake_and_check_dispatch(self):
        from agentkit.spi import Guardrail

        class G(Guardrail):
            def check(self, ctx, stage, payload):
                if payload.get("input") == "bad":
                    return {"verdict": "block", "reason": "policy"}
                return {"verdict": "allow"}

        base = FakeBase()
        base.start(lambda conn: None)
        plugin = PluginRuntime("t", guardrail=G())
        plugin.connect("127.0.0.1", base.port, None, 3.0)
        try:
            slots = [i["slot"] for i in base.hello["implements"]]
            self.assertIn("guardrails", slots)
            ctx = CallContext("t", "r", "")
            ok = plugin._dispatch(
                request_frame("g1", "guardrails", "check",
                              {"stage": "input", "payload": {"input": "fine"}}), ctx)
            self.assertEqual(ok.payload["verdict"], "allow")
            blocked = plugin._dispatch(
                request_frame("g2", "guardrails", "check",
                              {"stage": "input", "payload": {"input": "bad"}}), ctx)
            self.assertEqual(blocked.payload["verdict"], "block")
            self.assertEqual(blocked.payload["reason"], "policy")
        finally:
            plugin.close()
            base.join()
