"""消息管线的线上协议：帧编解码与 Envelope，与 Rust 侧 `transport` 一一对应。

帧 = 4 字节大端长度 + UTF-8 JSON。只依赖标准库。
"""
from __future__ import annotations

import json
import socket
from dataclasses import dataclass
from enum import Enum
from typing import Any, Dict, Optional

MAX_FRAME = 16 * 1024 * 1024
VERSION = 1


class Kind(Enum):
    HELLO = "hello"
    HELLO_ACK = "hello_ack"
    REQUEST = "request"
    RESPONSE = "response"
    EVENT = "event"
    CANCEL = "cancel"
    PING = "ping"
    PONG = "pong"


@dataclass
class ErrorBody:
    code: str
    message: str

    def to_dict(self) -> Dict[str, Any]:
        return {"code": self.code, "message": self.message}


@dataclass
class Envelope:
    """线上每一帧的外层结构。字段名与 Rust 侧一致（snake_case）。"""

    id: str
    kind: Kind
    slot: str = ""
    method: str = ""
    trace_id: str = ""
    payload: Any = None
    error: Optional[ErrorBody] = None
    deadline_ms: Optional[int] = None
    seq: Optional[int] = None
    v: int = VERSION

    def to_dict(self) -> Dict[str, Any]:
        d: Dict[str, Any] = {
            "v": self.v,
            "id": self.id,
            "kind": self.kind.value,
            "slot": self.slot,
            "method": self.method,
            "trace_id": self.trace_id,
            "payload": self.payload,
        }
        if self.error is not None:
            d["error"] = self.error.to_dict()
        if self.deadline_ms is not None:
            d["deadline_ms"] = self.deadline_ms
        if self.seq is not None:
            d["seq"] = self.seq
        return d

    @staticmethod
    def from_dict(d: Dict[str, Any]) -> "Envelope":
        err = d.get("error")
        return Envelope(
            id=d["id"],
            kind=Kind(d["kind"]),
            slot=d.get("slot") or "",
            method=d.get("method") or "",
            trace_id=d.get("trace_id") or "",
            payload=d.get("payload"),
            error=ErrorBody(err["code"], err["message"]) if err else None,
            deadline_ms=d.get("deadline_ms"),
            seq=d.get("seq"),
            v=d.get("v", VERSION),
        )

    # ---- 工厂方法 ----

    @staticmethod
    def hello(id_: str, payload: Any) -> "Envelope":
        return Envelope(id=id_, kind=Kind.HELLO, payload=payload)

    @staticmethod
    def hello_ack(id_: str, payload: Any) -> "Envelope":
        return Envelope(id=id_, kind=Kind.HELLO_ACK, payload=payload)

    @staticmethod
    def response(id_: str, trace_id: str, payload: Any) -> "Envelope":
        return Envelope(id=id_, kind=Kind.RESPONSE, trace_id=trace_id, payload=payload)

    @staticmethod
    def failure(id_: str, trace_id: str, code: str, message: str) -> "Envelope":
        return Envelope(id=id_, kind=Kind.RESPONSE, trace_id=trace_id, error=ErrorBody(code, message))

    @staticmethod
    def cancel(id_: str) -> "Envelope":
        """取消帧：id 是要取消的请求 id。"""
        return Envelope(id=id_, kind=Kind.CANCEL)

    @staticmethod
    def event(id_: str, method: str, payload: Any) -> "Envelope":
        """流式增量事件帧：id 是它所属的请求 id。"""
        return Envelope(id=id_, kind=Kind.EVENT, method=method, payload=payload)

    @staticmethod
    def pong(id_: str) -> "Envelope":
        """心跳应答：id 与对应 ping 相同。"""
        return Envelope(id=id_, kind=Kind.PONG)


def encode_frame(env: Envelope) -> bytes:
    body = json.dumps(env.to_dict(), ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if len(body) > MAX_FRAME:
        raise ValueError("frame too large: %d bytes" % len(body))
    return len(body).to_bytes(4, "big") + body


def _read_exact(sock: socket.socket, n: int) -> Optional[bytearray]:
    """读满 n 字节（recv_into + memoryview 零额外拼接拷贝）；对端关闭返回 None。"""
    if n == 0:
        return bytearray()
    buf = bytearray(n)
    view = memoryview(buf)
    got = 0
    while got < n:
        r = sock.recv_into(view[got:], n - got)
        if r == 0:
            return None
        got += r
    return buf


def read_frame(sock: socket.socket) -> Optional[Envelope]:
    """读一帧；对端在帧边界干净关闭时返回 None。"""
    head = _read_exact(sock, 4)
    if head is None:
        return None
    n = int.from_bytes(head, "big")
    if n > MAX_FRAME:
        raise ValueError("bad frame length: %d" % n)
    body = _read_exact(sock, n)
    if body is None:
        raise ConnectionError("connection closed mid-frame")
    # Python 3.6+ json.loads 直接接受 bytes/bytearray，省去 body.decode("utf-8") 整份拷贝。
    return Envelope.from_dict(json.loads(body))


def write_frame(sock: socket.socket, env: Envelope) -> None:
    sock.sendall(encode_frame(env))
