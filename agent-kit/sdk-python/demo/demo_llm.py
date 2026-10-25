"""演示用的"模型"：不调用任何真实模型，行为确定（与 Java DemoLlm 同语义，去掉 delegate）。

- `greet X` -> 调 greet 工具
- `save X` -> 调写类工具 save_note（需要人工审批，运行会挂起）
- 工具返回后复述结果；其他输入回显

声明了流式能力：最终文本按 8 字符一段经 DeltaEmitter 增量发出，演示 llm.delta。
"""
from __future__ import annotations

from agentkit.models import LlmRequest, LlmResponse, Message, Role, ToolCall
from agentkit.spi import DeltaEmitter, LlmProvider


class DemoLlm(LlmProvider):
    def name(self) -> str:
        return "py-demo-llm"

    def streaming(self) -> bool:
        return True

    def complete(self, ctx, request: LlmRequest) -> LlmResponse:
        last = next((m for m in reversed(request.messages) if m.role is not Role.SYSTEM), request.messages[-1])
        if last.role is Role.TOOL:
            return LlmResponse(Message.assistant("[py-llm] tool said: %s" % last.content))
        text = last.content
        if text.startswith("greet "):
            return LlmResponse(Message.assistant_tool_calls(
                [ToolCall(id="py-call-1", name="greet", arguments={"name": text[len("greet "):]})]))
        if text.startswith("save "):
            return LlmResponse(Message.assistant_tool_calls(
                [ToolCall(id="py-call-1", name="save_note", arguments={"text": text[len("save "):]})]))
        return LlmResponse(Message.assistant("[py-llm] echo: %s" % text))

    def complete_stream(self, ctx, request: LlmRequest, deltas: DeltaEmitter) -> LlmResponse:
        resp = self.complete(ctx, request)
        text = resp.message.content
        for i in range(0, len(text), 8):
            if ctx.cancelled():
                break  # 内核已取消这次调用，不再生成
            deltas.text(text[i:i + 8])
        return resp
