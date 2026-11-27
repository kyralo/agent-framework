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
class ToolCallDelta:
    """工具调用流式分片（id/name 可能只在首片出现）。"""
    index: int
    id: Optional[str] = None
    name: Optional[str] = None
    arguments_delta: str = ""

    def to_dict(self) -> Dict[str, Any]:
        d: Dict[str, Any] = {"index": self.index, "arguments_delta": self.arguments_delta}
        if self.id is not None:
            d["id"] = self.id
        if self.name is not None:
            d["name"] = self.name
        return d


@dataclass
class ContentPart:
    """多模态/推理内容块；字段按 type 取用，未用的字段为 None（序列化时省略）。"""
    type: str
    text: Optional[str] = None
    mime: Optional[str] = None
    data: Optional[str] = None
    detail: Optional[str] = None
    name: Optional[str] = None
    signature: Optional[str] = None

    def to_dict(self) -> Dict[str, Any]:
        d: Dict[str, Any] = {"type": self.type}
        for key in ("text", "mime", "data", "detail", "name", "signature"):
            value = getattr(self, key)
            if value is not None:
                d[key] = value
        return d

    @staticmethod
    def from_dict(d: Dict[str, Any]) -> "ContentPart":
        return ContentPart(
            type=d.get("type") or "text",
            text=d.get("text"), mime=d.get("mime"), data=d.get("data"),
            detail=d.get("detail"), name=d.get("name"), signature=d.get("signature"),
        )

    @staticmethod
    def text_part(text: str) -> "ContentPart":
        return ContentPart(type="text", text=text)

    @staticmethod
    def image(mime: str, data: str, detail: Optional[str] = None) -> "ContentPart":
        return ContentPart(type="image", mime=mime, data=data, detail=detail)

    @staticmethod
    def document(mime: str, data: str, name: Optional[str] = None) -> "ContentPart":
        return ContentPart(type="document", mime=mime, data=data, name=name)

    @staticmethod
    def reasoning(text: str, signature: Optional[str] = None) -> "ContentPart":
        return ContentPart(type="reasoning", text=text, signature=signature)


@dataclass
class Message:
    role: Role
    content: str = ""
    tool_calls: List[ToolCall] = field(default_factory=list)
    tool_call_id: Optional[str] = None
    parts: List[ContentPart] = field(default_factory=list)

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
    def assistant_tool_calls(calls: List[ToolCall], parts: Optional[List[ContentPart]] = None) -> "Message":
        return Message(role=Role.ASSISTANT, tool_calls=calls, parts=list(parts or []))

    @staticmethod
    def tool_result(call_id: str, content: str, parts: Optional[List[ContentPart]] = None) -> "Message":
        return Message(role=Role.TOOL, content=content, tool_call_id=call_id, parts=list(parts or []))

    def to_dict(self) -> Dict[str, Any]:
        d: Dict[str, Any] = {"role": self.role.value, "content": self.content}
        if self.tool_calls:
            d["tool_calls"] = [c.to_dict() for c in self.tool_calls]
        if self.tool_call_id is not None:
            d["tool_call_id"] = self.tool_call_id
        if self.parts:
            d["parts"] = [p.to_dict() for p in self.parts]
        return d

    @staticmethod
    def from_dict(d: Dict[str, Any]) -> "Message":
        return Message(
            role=Role(d["role"]),
            content=d.get("content") or "",
            tool_calls=[ToolCall.from_dict(c) for c in d.get("tool_calls") or []],
            tool_call_id=d.get("tool_call_id"),
            parts=[ContentPart.from_dict(p) for p in d.get("parts") or []],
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
    parts: List[ContentPart] = field(default_factory=list)

    @staticmethod
    def ok(content: str) -> "ToolResult":
        return ToolResult(content=content, is_error=False)

    @staticmethod
    def ok_with_parts(content: str, parts: List[ContentPart]) -> "ToolResult":
        return ToolResult(content=content, is_error=False, parts=parts)

    @staticmethod
    def error(content: str) -> "ToolResult":
        """错误以模型可读的文本回传，让模型有机会自我修正。"""
        return ToolResult(content=content, is_error=True)

    def to_dict(self) -> Dict[str, Any]:
        d: Dict[str, Any] = {"content": self.content, "is_error": self.is_error}
        if self.parts:
            d["parts"] = [p.to_dict() for p in self.parts]
        return d


@dataclass
class ModelParams:
    """单次模型调用的采样参数；None/空表示用 provider 默认值。"""
    temperature: Optional[float] = None
    top_p: Optional[float] = None
    max_tokens: Optional[int] = None
    stop: List[str] = field(default_factory=list)
    tool_choice: Optional[str] = None
    reasoning_effort: Optional[str] = None
    parallel_tool_calls: Optional[bool] = None

    @staticmethod
    def from_dict(d: Optional[Dict[str, Any]]) -> Optional["ModelParams"]:
        if not isinstance(d, dict):
            return None
        return ModelParams(
            temperature=d.get("temperature"),
            top_p=d.get("top_p"),
            max_tokens=d.get("max_tokens"),
            stop=list(d.get("stop") or []),
            tool_choice=d.get("tool_choice"),
            reasoning_effort=d.get("reasoning_effort"),
            parallel_tool_calls=d.get("parallel_tool_calls"),
        )


@dataclass
class ResponseFormat:
    """结构化输出要求：引擎按 schema 校验最终答案。"""
    name: str
    schema: Any
    strict: bool = False

    @staticmethod
    def from_dict(d: Optional[Dict[str, Any]]) -> Optional["ResponseFormat"]:
        if not isinstance(d, dict):
            return None
        return ResponseFormat(name=d.get("name") or "output", schema=d.get("schema") or {},
                              strict=bool(d.get("strict")))


@dataclass
class Usage:
    prompt_tokens: int = 0
    completion_tokens: int = 0
    total_tokens: int = 0
    cached_tokens: int = 0

    @staticmethod
    def from_dict(d: Optional[Dict[str, Any]]) -> Optional["Usage"]:
        if not isinstance(d, dict):
            return None
        return Usage(
            prompt_tokens=int(d.get("prompt_tokens") or 0),
            completion_tokens=int(d.get("completion_tokens") or 0),
            total_tokens=int(d.get("total_tokens") or 0),
            cached_tokens=int(d.get("cached_tokens") or 0),
        )

    def to_dict(self) -> Dict[str, int]:
        return {
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.total_tokens,
            "cached_tokens": self.cached_tokens,
        }


@dataclass
class LlmRequest:
    messages: List[Message] = field(default_factory=list)
    tools: List[ToolSpec] = field(default_factory=list)
    # 引擎每步生成的独立状态栏（步数/预算/工具计数/时间）。不进 messages，
    # 由 adapter 放到 system 尾部或独立块，避免破坏增量前缀 / KV Cache。
    status_bar: Optional[str] = None
    params: Optional[ModelParams] = None
    response_format: Optional[ResponseFormat] = None

    @staticmethod
    def from_dict(d: Dict[str, Any]) -> "LlmRequest":
        return LlmRequest(
            messages=[Message.from_dict(m) for m in d.get("messages") or []],
            tools=[_spec_from_dict(t) for t in d.get("tools") or []],
            status_bar=d.get("status_bar"),
            params=ModelParams.from_dict(d.get("params")),
            response_format=ResponseFormat.from_dict(d.get("response_format")),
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
    # provider 上报的 token 用量；0 表示未上报。引擎据此发 LlmUsage 事件并做成本预算。
    total_tokens: int = 0
    usage: Optional[Usage] = None
    finish_reason: Optional[str] = None
    structured: Any = None

    def to_dict(self) -> Dict[str, Any]:
        total = self.total_tokens or (self.usage.total_tokens if self.usage else 0)
        out: Dict[str, Any] = {"message": self.message.to_dict(), "total_tokens": total}
        if self.usage is not None:
            out["usage"] = self.usage.to_dict()
        if self.finish_reason is not None:
            out["finish_reason"] = self.finish_reason
        if self.structured is not None:
            out["structured"] = self.structured
        return out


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
