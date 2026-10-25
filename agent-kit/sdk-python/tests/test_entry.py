"""ControlClient 的请求形状与响应解析测试（进程内假基座）。"""
from __future__ import annotations

import socket
import threading
import unittest

from agentkit.entry import AgentException, ControlClient, RunResult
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
            r = client.run("hello", profile="worker", session_id="s-9", roles=["operator"])
            self.assertEqual(len(base.requests), 1)
            req = base.requests[0]
            self.assertEqual((req.slot, req.method, req.id), ("agent", "run", "r1"))
            self.assertEqual(req.payload["input"], "hello")
            self.assertEqual(req.payload["profile"], "worker")
            self.assertEqual(req.payload["session_id"], "s-9")
            self.assertEqual(req.payload["roles"], ["operator"], "roles 应进入 run 请求")

            self.assertTrue(r.finished())
            self.assertEqual(r.answer, "hello back")
            self.assertEqual(r.run_id, "r-1")
            self.assertEqual(r.steps, 2)
            self.assertEqual(len(r.events), 1)
            self.assertIsNone(r.resume_token)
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


if __name__ == "__main__":
    unittest.main()
