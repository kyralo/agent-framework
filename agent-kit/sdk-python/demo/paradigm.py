"""四范式流水线演示:Planning → Tool Use → Multi-agent → Reflection。

一条 ParadigmLlm 按消息内容路由三种角色(writer / checker / critic),
不是三个并列的 demo,而是一条编排好的流水线:

  writer: todo_write(计划) → fetch_data(工具) → delegate(checker) → 写 v1 → critic 打回 → 写 v2 → PASS
  checker: team_note_write(共享黑板) → 返回检查结果
  critic:  审查答案内容 → PASS / REVIEW 反馈
"""
from __future__ import annotations

from typing import Any

from agentkit.models import LlmRequest, LlmResponse, Message, Role, ToolCall, ToolResult, ToolSpec
from agentkit.spi import DeltaEmitter, LlmProvider, Tool


def _all_text(msgs):
    return " ".join(m.content for m in msgs)


def _tool_calls_of(msgs):
    return [tc for m in msgs for tc in m.tool_calls]


def _tc(id_, name, args):
    return ToolCall(id=id_, name=name, arguments=args)


class ParadigmLlm(LlmProvider):
    """一条 LLM 路由三种角色;角色由消息内容决定,不是并列调用。"""

    def __init__(self):
        self._writer_calls = 0

    def name(self):
        return "paradigm-llm"

    def streaming(self):
        return False

    def complete(self, ctx, request: LlmRequest) -> LlmResponse:
        msgs = request.messages
        text = _all_text(msgs)

        # ---- critic(评审门子运行):消息里有 review-gate 格式化文本 ----
        if "请审查" in text:
            if "v1" in text:
                return LlmResponse(Message.assistant("REVIEW: add error handling and retry logic"))
            return LlmResponse(Message.assistant("PASS: spec is complete"))

        # ---- checker(delegate 子运行):用户消息以 check: 开头 ----
        last_user = next((m.content for m in reversed(msgs) if m.role is Role.USER), "")
        if last_user.startswith("check:"):
            if any(m.role is Role.TOOL for m in msgs[-2:]):
                return LlmResponse(Message.assistant("CHECK: passed, data is consistent"))
            return LlmResponse(Message.assistant_tool_calls([
                _tc("chk1", "team_note_write", {"text": "checker verified: data source is reliable"})
            ]))

        # ---- writer(根运行):按步推进流水线 ----
        self._writer_calls += 1
        done_tools = [tc.name for tc in _tool_calls_of(msgs)]

        if "todo_write" not in done_tools:
            return LlmResponse(Message.assistant_tool_calls([
                _tc("plan1", "todo_write", {"todos": [
                    {"text": "gather requirements", "status": "pending"},
                    {"text": "delegate check", "status": "pending"},
                    {"text": "write spec", "status": "pending"},
                ]})
            ]))

        if "fetch_data" not in done_tools:
            return LlmResponse(Message.assistant_tool_calls([
                _tc("fetch1", "fetch_data", {"topic": "api design"})
            ]))

        if "delegate" not in done_tools:
            return LlmResponse(Message.assistant_tool_calls([
                _tc("del1", "delegate", {"profile": "checker", "input": "check: api design data"})
            ]))

        if self._writer_calls <= 4:
            return LlmResponse(Message.assistant(
                "SPEC v1: basic API design with endpoints and data models"
            ))

        return LlmResponse(Message.assistant(
            "SPEC v2: complete API design with error handling, retry logic, rate limiting, and monitoring"
        ))


class FetchDataTool(Tool):
    """演示工具:返回固定数据(实际场景应查库/调 API)。"""

    def spec(self) -> ToolSpec:
        return ToolSpec(name="fetch_data", description="Fetch data for a topic.",
                        parameters={"type": "object",
                                    "properties": {"topic": {"type": "string"}},
                                    "required": ["topic"]},
                        side_effect="read", timeout_ms=2000)

    def invoke(self, ctx, args) -> ToolResult:
        topic = (args or {}).get("topic") or ""
        return ToolResult.ok("data for {}: 3 endpoints, 2 models, 1 auth flow".format(topic))
