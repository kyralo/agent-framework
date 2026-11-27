"""对外扩展层的抽象接口（SPI）。与 Rust `contracts`、Java `spi` 包一一对应。

当前管线已接通的槽位：llm（replace）与 tools（add）。
"""
from __future__ import annotations

from abc import ABC, abstractmethod
from typing import Any

from .models import CallContext, LlmRequest, LlmResponse, ToolCallDelta, ToolResult, ToolSpec


class DeltaEmitter:
    """流式输出的出口：模型层把文本增量经它发给基座（llm.delta 事件）。

    本 SDK 的实现由 runtime 注入；这里给出类型占位，业务代码只依赖 text()。
    """

    def text(self, delta: str) -> None:
        raise NotImplementedError

    def reasoning(self, delta: str) -> None:
        """推理/thinking 增量（v2；旧实现可忽略）。"""
        return None

    def tool_call(self, delta: "ToolCallDelta") -> None:
        """工具调用分片（v2；旧实现可忽略）。"""
        return None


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

    def on_context(self, ctx: "CallContext", messages=None, tools=None, status_bar=None):
        """上下文级(组装后、发送前):返回 dict(带 "messages")= 整体替换上下文;
        返回字符串 = 拦截本次模型调用;None = 放行。改写只应动 system 头/追加尾部(前缀稳定)。"""

    def on_memory_write(self, ctx: "CallContext", source: str = "", key: str = "", value: str = ""):
        """记忆写入(三条来源 model/engine/experience):返回非 None 字符串 = 拒绝写入(reason)。"""

    def on_memory_read(self, ctx: "CallContext", query: str = "", results=None):
        """记忆读取出站过滤:返回过滤后的 list(可原地修改传入 list)。默认原样放行。"""
        return results

    def on_suspend(self, ctx: "CallContext", reason: str = ""):
        """运行挂起通知(审批流)。仅观察。"""

    def on_resume(self, ctx: "CallContext", approved: bool = False):
        """运行恢复通知。仅观察。"""


class ContextAssembler(ABC):
    """上下文组装（replace 槽位，经管线）：内核 fail-open——抛异常/返回 None 回退内置组装器。"""

    @abstractmethod
    def assemble(self, system: "str | None", history: "list", memory_notes: "list", budget_chars: int) -> "list":
        """返回发给模型的消息列表；首条应为 system（或与传入历史首条一致——前缀稳定）。"""
        ...


class Planner(ABC):
    """任务规划（replace 槽位，经管线）：错误透传——规划失败会使 run 失败。"""

    @abstractmethod
    def plan(self, goal: str) -> "list[str]":
        ...


class Tracer(ABC):
    """追踪（replace 槽位，经管线）：fail-open——抛异常仅记日志。"""

    @abstractmethod
    def span(self, ctx: "CallContext", name: str, detail: str) -> None:
        ...


class Evaluator(ABC):
    """评测判分（replace 槽位，经管线）：fail-closed——失败/异常按 FAIL 处理。"""

    @abstractmethod
    def evaluate(self, expected: str, actual: str) -> dict:
        """返回 {"passed": bool, "detail": str}。"""
        ...


class Guardrail(ABC):
    """内容策略（add 槽位，经管线）：fail-closed——异常/未知 verdict 由内核按拒绝处理。

    check 返回 {"verdict": "allow"} 或 {"verdict": "block", "reason": "..."}；
    同一插件的多条策略可在实现内部自行聚合（内核负责跨插件并行）。
    """

    @abstractmethod
    def check(self, ctx: "CallContext", stage: str, payload: dict) -> dict:
        ...


class MemoryStore(ABC):
    """长期记忆（replace 槽位，经管线）：错误透传——引擎自动记忆写入失败会使该 run Failed。"""

    @abstractmethod
    def remember(self, key: str, value: str) -> None:
        ...

    @abstractmethod
    def recall(self, query: str) -> "list[str]":
        ...


class Sandbox(ABC):
    """隔离执行（replace 槽位，经管线）：内核注册 run_command 工具；超时/输出上限由实现负责。"""

    @abstractmethod
    def exec(self, command: str) -> dict:
        """返回 {"stdout": str, "stderr": str, "exit_code": int}。"""
        ...


class StateStore(ABC):
    """检查点/草稿区（replace 槽位，经管线）：状态为不透明 dict（内核 RunState 形状）。
    错误透传——保存失败会使该 run Failed；事件持久化/blob 回收仅内核 sqlite 内置后端。"""

    @abstractmethod
    def save_run(self, state: dict) -> None:
        ...

    @abstractmethod
    def load_run(self, run_id: str) -> "dict | None":
        ...

    @abstractmethod
    def save_scratch(self, session_id: str, scratch: dict) -> None:
        ...

    @abstractmethod
    def load_scratch(self, session_id: str) -> "dict | None":
        ...
