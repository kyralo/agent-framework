"""ControlClient 的请求形状与响应解析测试（进程内假基座）。"""
from __future__ import annotations

import socket
import threading
import unittest

from agentkit.entry import AgentException, AgentKit, ControlClient, RunResult
from agentkit.protocol import Envelope, Kind, read_frame, write_frame


class FakeControlBase:
    def __init__(self):
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(1)
        self.port = self.listener.getsockname()[1]
        self.requests = []
        self.done = threading.Event()
        self.failure = None

    def start(self, on_request):
        def run():
            try:
                conn, _ = self.listener.accept()
                conn.settimeout(15)
                hello = read_frame(conn)
                write_frame(conn, Envelope.hello_ack(hello.id, {"accepted": []}))
                while True:
                    req = read_frame(conn)
                    if req is None:
                        break
                    if req.kind is not Kind.REQUEST:
                        continue
                    self.requests.append(req)
                    reply = on_request(req)
                    if reply is None:
                        return  # 连接交给测试逻辑收尾
                    write_frame(conn, reply)
                    if req.method == "shutdown":
                        return
            except Exception as e:  # noqa: BLE001
                self.failure = e
            finally:
                self.done.set()

        threading.Thread(target=run, daemon=True).start()


def run_result_reply(req):
    return Envelope.response(req.id, "", {
        "run_id": "r-1", "session_id": "s-1", "status": "finished",
        "answer": "hello back", "steps": 2,
        "events": [{"type": "run_started", "run_id": "r-1"}],
        "resume_token": None, "suspended_reason": None,
    })


class ControlClientTest(unittest.TestCase):
    def test_run_shape_and_parse(self):
        base = FakeControlBase()
        base.start(run_result_reply)
        client = ControlClient.connect("127.0.0.1", base.port, None)
        try:
            r = client.run("hello", profile="worker", session_id="s-9", roles=["operator"],
                           continue_session=True)
            self.assertEqual(len(base.requests), 1)
            req = base.requests[0]
            self.assertEqual((req.slot, req.method, req.id), ("agent", "run", "r1"))
            self.assertEqual(req.payload["input"], "hello")
            self.assertEqual(req.payload["profile"], "worker")
            self.assertEqual(req.payload["session_id"], "s-9")
            self.assertEqual(req.payload["roles"], ["operator"], "roles 应进入 run 请求")
            self.assertTrue(req.payload["continue_session"], "continue_session 应进入 run 请求")

            self.assertTrue(r.finished())
            self.assertEqual(r.answer, "hello back")
            self.assertEqual(r.run_id, "r-1")
            self.assertEqual(r.steps, 2)
            self.assertEqual(len(r.events), 1)
            self.assertIsNone(r.resume_token)
        finally:
            client.close()
            base.done.wait(3)

    def test_list_runs_returns_payload(self):
        base = FakeControlBase()
        base.start(lambda req: Envelope.response(req.id, "", {
            "runs": [{"run_id": "r-1", "profile": "default", "depth": 0,
                      "parent_run_id": None, "session_id": "s-1",
                      "status": "running", "steps": 3}],
        }))
        client = ControlClient.connect("127.0.0.1", base.port, None)
        try:
            runs = client.list_runs()
            self.assertEqual(len(base.requests), 1)
            self.assertEqual((base.requests[0].slot, base.requests[0].method), ("agent", "list_runs"))
            self.assertEqual(runs["runs"][0]["run_id"], "r-1")
            self.assertEqual(runs["runs"][0]["status"], "running")
        finally:
            client.close()
            base.done.wait(3)

    def test_error_response_maps_to_exception(self):
        base = FakeControlBase()
        base.start(lambda req: Envelope.failure(req.id, "", "bad_request", "input is required"))
        client = ControlClient.connect("127.0.0.1", base.port, None)
        try:
            with self.assertRaises(AgentException) as ctx:
                client.run("x")
            self.assertEqual(ctx.exception.code, "bad_request")
        finally:
            client.close()
            base.done.wait(3)

    def test_runresult_suspended_helpers(self):
        r = RunResult.from_dict({"run_id": "r", "session_id": "s", "status": "suspended",
                                 "answer": None, "steps": 1, "events": [],
                                 "resume_token": "r:n", "suspended_reason": "save_note wants to write"})
        self.assertTrue(r.suspended())
        self.assertFalse(r.finished())
        self.assertEqual(r.resume_token, "r:n")


class ControlConcurrencyTest(unittest.TestCase):
    def test_cancel_can_be_sent_while_run_is_in_flight(self):
        """控制连接必须并发：run 等待结果期间另一个线程的 cancel 也能送达。"""
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        port = listener.getsockname()[1]
        run_seen = threading.Event()
        done = threading.Event()
        failures = []

        def serve():
            try:
                conn, _ = listener.accept()
                conn.settimeout(15)
                hello = read_frame(conn)
                write_frame(conn, Envelope.hello_ack(hello.id, {"accepted": []}))
                run_req = None
                while True:
                    req = read_frame(conn)
                    if req is None:
                        break
                    if req.kind is not Kind.REQUEST:
                        continue
                    if req.method == "run":
                        run_req = req
                        run_seen.set()
                    elif req.method == "cancel":
                        # 先回 cancel，再回 run：串行客户端会卡在 run 的读上，
                        # 永远送不到 cancel。
                        write_frame(conn, Envelope.response(req.id, "", {
                            "cancelled": True, "run_id": req.payload["run_id"]}))
                        if run_req is not None:
                            write_frame(conn, Envelope.response(run_req.id, "", {
                                "run_id": "r-1", "session_id": "s-1", "status": "cancelled",
                                "answer": None, "steps": 1, "events": [],
                                "resume_token": None, "suspended_reason": None}))
            except Exception as e:  # noqa: BLE001
                failures.append(e)
            finally:
                done.set()
                listener.close()

        threading.Thread(target=serve, daemon=True).start()
        client = ControlClient.connect("127.0.0.1", port, None)
        outcome = {}

        def run_call():
            outcome["run"] = client.run("slow")

        t = threading.Thread(target=run_call)
        t.start()
        try:
            self.assertTrue(run_seen.wait(3), "run 请求应已发出")
            self.assertTrue(client.cancel("r-1"), "在途 cancel 应返回 true")
            t.join(3)
            self.assertFalse(t.is_alive(), "run 调用应收到取消后的响应")
            self.assertEqual(outcome["run"].status, "cancelled")
            self.assertEqual(failures, [])
        finally:
            client.close()
            done.wait(3)


class ControlReconnectTest(unittest.TestCase):
    def test_disconnect_replays_same_request_id_and_session(self):
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(2)
        port = listener.getsockname()[1]
        hellos = []
        requests = []
        failures = []
        done = threading.Event()

        def serve():
            try:
                # 第一条连接：收下 run 后直接断开，不回响应（模拟控制连接闪断）
                conn, _ = listener.accept()
                conn.settimeout(5)
                hello = read_frame(conn)
                hellos.append(hello.payload)
                write_frame(conn, Envelope.hello_ack(hello.id, {
                    "accepted": [], "resumable": True,
                    "server": {"version": "test", "protocol": 1,
                               "features": ["event_seq", "control_resume"]},
                }))
                requests.append(read_frame(conn))
                conn.close()

                # 第二条连接：同一 session_id，客户端用原请求 id + payload 重放
                conn2, _ = listener.accept()
                conn2.settimeout(5)
                hello2 = read_frame(conn2)
                hellos.append(hello2.payload)
                write_frame(conn2, Envelope.hello_ack(hello2.id, {
                    "accepted": [], "resumable": True,
                    "server": {"version": "test", "protocol": 1,
                               "features": ["event_seq", "control_resume"]},
                }))
                req2 = read_frame(conn2)
                requests.append(req2)
                write_frame(conn2, run_result_reply(req2))
                while read_frame(conn2) is not None:
                    pass
            except Exception as e:  # noqa: BLE001
                failures.append(e)
            finally:
                done.set()
                listener.close()

        threading.Thread(target=serve, daemon=True).start()
        client = ControlClient.connect("127.0.0.1", port, None)
        try:
            r = client.run("hello")
            self.assertEqual(r.answer, "hello back")
            self.assertEqual([req.id for req in requests], ["r1", "r1"],
                             "重连必须复用原请求 id")
            self.assertEqual(requests[0].payload, requests[1].payload,
                             "重连必须复用原 payload")
            self.assertEqual(hellos[0]["session_id"], hellos[1]["session_id"],
                             "重连必须复用同一控制会话 id")
            self.assertTrue(hellos[0]["session_id"])
            self.assertTrue(client.resumable())
            self.assertEqual(client.server_info()["features"], ["event_seq", "control_resume"])
            self.assertEqual(failures, [])
        finally:
            client.close()
            done.wait(3)


class AgentKitEvaluateTest(unittest.TestCase):
    """AgentKit.evaluate：入口侧评测编排（不拉起基座，run 打桩）。"""

    def test_evaluate_aggregates_pass_metrics(self):
        import unittest.mock as mock
        answers = iter(["echo: hello", "echo: hello", "wrong", "wrong"])
        # profile 透传是"评的是目标 agent"的前提——历史缺陷正是 profile 被丢掉
        seen_profiles = []

        def fake_run(input_text, profile=None):
            seen_profiles.append(profile)
            rr = mock.MagicMock()
            rr.answer = next(answers)
            rr.steps = 2
            rr.status = "finished"
            return rr

        with mock.patch.object(AgentKit, "run", side_effect=fake_run):
            kit = AgentKit.__new__(AgentKit)
            judge_calls = []
            report = kit.evaluate(
                [
                    {"name": "rule", "input": "hello", "expect": "exact:echo: hello", "profile": ""},
                    {"name": "open", "input": "poem", "expect": "judge:须押韵", "profile": "writer"},
                ],
                k=2,
                judge=lambda criteria, answer: judge_calls.append(criteria) or (answer == "echo: hello"),
            )
        self.assertEqual(report["summary"]["pass_at_k"], 0.5)
        self.assertEqual(report["summary"]["pass_hat_k"], 0.5)
        self.assertEqual(report["summary"]["tasks"], 2)
        self.assertEqual(report["summary"]["runs"], 4)
        # profile 透传:空串视同未设置(与 TS || / Java isEmpty 一致),声明了的用任务自己的
        self.assertEqual(seen_profiles, [None, None, "writer", "writer"])
        t1 = report["tasks"][0]
        self.assertTrue(all(r["pass"] for r in t1["runs"]))
        t2 = report["tasks"][1]
        self.assertEqual(len(judge_calls), 2)
        # judge 回调按答案判分:task2 的两次回答都是 wrong → 全挂
        self.assertFalse(t2["runs"][0]["pass"])
        self.assertFalse(t2["runs"][1]["pass"])
        self.assertEqual(t2["pass_at_k"], 0.0)
        self.assertEqual(t2["pass_hat_k"], 0.0)

    def test_evaluate_requires_k_ge_one(self):
        kit = AgentKit.__new__(AgentKit)
        with self.assertRaises(ValueError):
            kit.evaluate([{"input": "x", "expect": "x"}], k=0)

    def test_evaluate_rule_matching_trims_actual_output_but_not_expected(self):
        """三语言 + 内核一致语义：exact 只忽略实际输出首尾空白，期望值按字面比较；
        缺省 contains 也基于 trim 后的实际输出。"""
        import unittest.mock as mock
        answers = iter([" abc \n", "abc", " foo ", "foo"])

        def fake_run(input_text, profile=None):
            rr = mock.MagicMock()
            rr.answer = next(answers)
            rr.steps = 1
            rr.status = "finished"
            return rr

        with mock.patch.object(AgentKit, "run", side_effect=fake_run):
            kit = AgentKit.__new__(AgentKit)
            report = kit.evaluate(
                [
                    {"name": "exact-trims-actual", "input": "a", "expect": "exact:abc"},
                    {"name": "exact-keeps-needle", "input": "b", "expect": "exact: abc "},
                    {"name": "default-trims-actual", "input": "c", "expect": " foo "},
                    {"name": "default-contains", "input": "d", "expect": "foo"},
                ],
                k=1,
            )
        runs = [t["runs"][0]["pass"] for t in report["tasks"]]
        self.assertEqual(runs, [True, False, False, True])


if __name__ == "__main__":
    unittest.main()
