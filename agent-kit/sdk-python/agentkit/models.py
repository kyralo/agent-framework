"""跨层共享的数据模型。字段名即线上协议字段名（snake_case JSON），
与 Rust 侧 `contracts::model` 一一对应。
"""
from __future__ import annotations

import threading
from dataclasses import dataclass, field
from enum import Enum
from typing import Any, Dict, List, Optional


class Role(Enum):
    SYSTEM = "system"
    USER = "user"
    ASSISTANT = "assistant"
    TOOL = "tool"


@dataclass
class ToolCall:
    id: str
    name: str
    arguments: Any = None

    def to_dict(self) -> Dict[str, Any]:
        return {"id": self.id, "name": self.name, "arguments": self.arguments}

    @staticmethod
    def from_dict(d: Dict[str, Any]) -> "ToolCall":
        return ToolCall(id=d["id"], name=d["name"], arguments=d.get("arguments"))


@dataclass
class Message:
    role: Role
    content: str = ""
    tool_calls: List[ToolCall] = field(default_factory=list)
    tool_call_id: Optional[str] = None

    @staticmethod
    def system(content: str) -> "Message":
        return Message(role=Role.SYSTEM, content=content)

    @staticmethod
    def user(content: str) -> "Message":
        return Message(role=Role.USER, content=content)

    @staticmethod
    def assistant(content: str) -> "Message":
        return Message(role=Role.ASSISTANT, content=content)

    @staticmethod
    def assistant_tool_calls(calls: List[ToolCall]) -> "Message":
        return Message(role=Role.ASSISTANT, tool_calls=calls)

    @staticmethod
    def tool_result(call_id: str, content: str) -> "Message":
        return Message(role=Role.TOOL, content=content, tool_call_id=call_id)

    def to_dict(self) -> Dict[str, Any]:
        d: Dict[str, Any] = {"role": self.role.value, "content": self.content}
        if self.tool_calls:
            d["tool_calls"] = [c.to_dict() for c in self.tool_calls]
        if self.tool_call_id is not None:
            d["tool_call_id"] = self.tool_call_id
        return d

    @staticmethod
    def from_dict(d: Dict[str, Any]) -> "Message":
        return Message(
            role=Role(d["role"]),
            content=d.get("content") or "",
            tool_calls=[ToolCall.from_dict(c) for c in d.get("tool_calls") or []],
            tool_call_id=d.get("tool_call_id"),
        )


@dataclass
class ToolSpec:
    """工具自描述；side_effect 决定权限走向，timeout_ms 由内核强制执行。"""

    name: str
    description: str = ""
    parameters: Any = None
    side_effect: str = "read"  # read / write / dangerous
    timeout_ms: int = 5000

    def to_dict(self) -> Dict[str, Any]:
        return {
            "name": self.name,
            "description": self.description,
            "parameters": self.parameters if self.parameters is not None else {},
            "side_effect": self.side_effect,
            "timeout_ms": self.timeout_ms,
        }


@dataclass
class ToolResult:
    content: str
    is_error: bool = False

    @staticmethod
    def ok(content: str) -> "ToolResult":
        return ToolResult(content=content, is_error=False)

    @staticmethod
    def error(content: str) -> "ToolResult":
        """错误以模型可读的文本回传，让模型有机会自我修正。"""
        return ToolResult(content=content, is_error=True)


@dataclass
class LlmRequest:
    messages: List[Message] = field(default_factory=list)
    tools: List[ToolSpec] = field(default_factory=list)

    @staticmethod
    def from_dict(d: Dict[str, Any]) -> "LlmRequest":
        return LlmRequest(
            messages=[Message.from_dict(m) for m in d.get("messages") or []],
            tools=[_spec_from_dict(t) for t in d.get("tools") or []],
        )


def _spec_from_dict(t: Dict[str, Any]) -> ToolSpec:
    return ToolSpec(
        name=t["name"],
        description=t.get("description") or "",
        parameters=t.get("parameters"),
        side_effect=t.get("side_effect") or "read",
        timeout_ms=int(t.get("timeout_ms") or 5000),
    )


@dataclass
class LlmResponse:
    message: Message

    def to_dict(self) -> Dict[str, Any]:
        return {"message": self.message.to_dict()}


class CallCancelled(Exception):
    """内核已取消这次调用（check_cancelled 抛出）。"""


class CallContext:
    """基座随每次调用透传的上下文。

    内核超时后会发 cancel 帧：运行时把对应的调用标记为已取消，
    长任务应轮询 cancelled() 或在合适的间隙调用 check_cancelled() 提前退出。
    """

    def __init__(self, trace_id: str = "", run_id: str = "", idempotency_key: str = "",
                 roles: Optional[List[str]] = None,
                 cancelled: Optional[threading.Event] = None):
        self.trace_id = trace_id or ""
        self.run_id = run_id or ""
        self.idempotency_key = idempotency_key or ""
        self.roles: List[str] = list(roles or [])
        self._cancelled = cancelled if cancelled is not None else threading.Event()

    def cancelled(self) -> bool:
        return self._cancelled.is_set()

    def check_cancelled(self) -> None:
        if self._cancelled.is_set():
            raise CallCancelled("call cancelled by the engine")

    def mark_cancelled(self) -> None:
        self._cancelled.set()
