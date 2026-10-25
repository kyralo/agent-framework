"""对外扩展层的抽象接口（SPI）。与 Rust `contracts`、Java `spi` 包一一对应。

当前管线已接通的槽位：llm（replace）与 tools（add）。
"""
from __future__ import annotations

from abc import ABC, abstractmethod
from typing import Any

from .models import CallContext, LlmRequest, LlmResponse, ToolResult, ToolSpec


class DeltaEmitter:
    """流式输出的出口：模型层把文本增量经它发给基座（llm.delta 事件）。

    本 SDK 的实现由 runtime 注入；这里给出类型占位，业务代码只依赖 text()。
    """

    def text(self, delta: str) -> None:
        raise NotImplementedError


class LlmProvider(ABC):
    """模型层。单实现槽位：注册后替换骨架内置模型。"""

    @abstractmethod
    def name(self) -> str:
        ...

    @abstractmethod
    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        ...

    def streaming(self) -> bool:
        """是否提供真正的流式增量；为真时内核走 complete_stream。"""
        return False

    def complete_stream(self, ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter) -> LlmResponse:
        """流式调用：增量文本经 deltas 发出，返回值等价 complete 的结果。

        默认实现退化为非流式：调用 complete 后一次性发出全部文本，
        旧实现不改代码就获得统一的"一次增量"事件流。
        """
        resp = self.complete(ctx, request)
        if resp.message.content:
            deltas.text(resp.message.content)
        return resp


class Tool(ABC):
    """工具。多实现槽位：与内置工具及其他插件的工具并存，名字不能冲突。

    invoke 可能被并发调用（同一步的只读工具并行）。
    """

    @abstractmethod
    def spec(self) -> ToolSpec:
        ...

    @abstractmethod
    def invoke(self, ctx: CallContext, args: Any) -> ToolResult:
        ...


class Verdict:
    """权限裁决结果。"""
    def __init__(self, decision: str, reason: str = ""):
        self.decision = decision  # "allow" / "ask" / "deny"
        self.reason = reason

    @staticmethod
    def allow():
        return Verdict("allow")

    @staticmethod
    def ask(reason: str):
        return Verdict("ask", reason)

    @staticmethod
    def deny(reason: str):
        return Verdict("deny", reason)


class PermissionPolicy(ABC):
    """权限策略(replace 槽位,经管线):引擎每次工具调用前询问。

    注意 fail-closed 语义:实现抛异常/超时时引擎按 deny 处理——
    权限插件故障等于拒绝,不要在实现里吞错误放行。
    """

    @abstractmethod
    def check(self, ctx: "CallContext", tool: str, side_effect: str, arguments) -> Verdict:
        ...


class Hook(ABC):
    """工具调用前后拦截(intercept 槽位,经管线)。

    fail-open 语义:实现抛异常时引擎跳过该 hook(不阻断主流程)——
    观测类扩展不应因其故障影响任务执行。返回字符串表示拦截本次调用。
    """

    @abstractmethod
    def on_tool(self, ctx: "CallContext", phase: str, tool: str, call_id: str,
                arguments=None, result_preview: str = "", is_error: bool = False):
        """phase 为 "before" 或 "after"。before 返回非 None 字符串 = 拦截(reason)。"""
        ...

    def on_run(self, ctx: "CallContext", phase: str, input: str = "",
               status: str = "", steps: int = 0, answer_preview: str = ""):
        """run 级:before 返回字符串 = 拦截整个任务;after 提供 status/steps/answer 预览。"""

    def on_llm(self, ctx: "CallContext", phase: str, messages=None, tools=None,
               response_preview: str = ""):
        """LLM 级:before 返回 dict(带 "messages")= 改写请求;返回字符串 = 拦截。"""
