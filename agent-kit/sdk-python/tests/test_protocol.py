"""协议层的线上形状与帧编解码测试。"""
from __future__ import annotations

import json
import socket
import unittest

from agentkit.protocol import Envelope, ErrorBody, Kind, encode_frame, read_frame, write_frame


class EnvelopeWireTest(unittest.TestCase):
    def test_request_serializes_trace_id_and_deadline(self):
        env = Envelope(id="c7", kind=Kind.REQUEST, slot="llm", method="complete",
                       trace_id="t-1", payload={"a": 1}, deadline_ms=12345)
        d = env.to_dict()
        self.assertEqual(d["trace_id"], "t-1")
        self.assertEqual(d["deadline_ms"], 12345)
        back = Envelope.from_dict(json.loads(json.dumps(d)))
        self.assertIs(back.kind, Kind.REQUEST)
        self.assertEqual(back.id, "c7")
        self.assertEqual(back.slot, "llm")
        self.assertEqual(back.deadline_ms, 12345)
        self.assertIsNone(back.error)

    def test_none_fields_are_omitted(self):
        d = Envelope(id="r1", kind=Kind.RESPONSE, payload={}).to_dict()
        self.assertNotIn("deadline_ms", d)
        self.assertNotIn("error", d)

    def test_failure_roundtrip(self):
        env = Envelope.failure("r2", "t", "bad_request", "input is required")
        d = env.to_dict()
        self.assertEqual(d["error"], {"code": "bad_request", "message": "input is required"})
        back = Envelope.from_dict(d)
        self.assertEqual(back.error, ErrorBody("bad_request", "input is required"))

    def test_cancel_and_event_factories(self):
        cancel = Envelope.cancel("c9")
        self.assertIs(cancel.kind, Kind.CANCEL)
        self.assertEqual(cancel.id, "c9")
        delta = Envelope.event("c9", "llm.delta", {"seq": 0, "text": "hi"})
        self.assertIs(delta.kind, Kind.EVENT)
        self.assertEqual(delta.method, "llm.delta")

    def test_unknown_extra_fields_are_ignored(self):
        d = {"v": 1, "id": "x", "kind": "response", "slot": "", "method": "",
             "trace_id": "", "payload": None, "future_field": True}
        env = Envelope.from_dict(d)
        self.assertIs(env.kind, Kind.RESPONSE)


class FrameCodecTest(unittest.TestCase):
    def test_roundtrip_over_socketpair(self):
        a, b = socket.socketpair()
        try:
            env = Envelope(id="c1", kind=Kind.REQUEST, slot="tools", method="invoke",
                           trace_id="t", payload={"text": "你好"}, deadline_ms=99)
            write_frame(a, env)
            back = read_frame(b)
            self.assertEqual(back.id, "c1")
            self.assertEqual(back.payload, {"text": "你好"})
            self.assertEqual(back.deadline_ms, 99)
        finally:
            a.close()
            b.close()

    def test_clean_close_returns_none(self):
        a, b = socket.socketpair()
        try:
            a.close()
            self.assertIsNone(read_frame(b))
        finally:
            b.close()

    def test_truncated_frame_raises(self):
        a, b = socket.socketpair()
        try:
            frame = encode_frame(Envelope(id="c1", kind=Kind.RESPONSE, payload={}))
            b.sendall(frame[:-1])
            b.close()
            with self.assertRaises(ConnectionError):
                read_frame(a)
        finally:
            a.close()


if __name__ == "__main__":
    unittest.main()
