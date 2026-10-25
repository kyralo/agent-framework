"""演示工具：一个只读的问候和一个需要审批的写操作。"""
from __future__ import annotations

from agentkit.models import ToolResult, ToolSpec
from agentkit.spi import Tool


class GreetTool(Tool):
    def spec(self) -> ToolSpec:
        return ToolSpec(name="greet", description="Greet someone by name (implemented in Python).",
                        parameters={"type": "object",
                                    "properties": {"name": {"type": "string"}},
                                    "required": ["name"]},
                        side_effect="read", timeout_ms=2000)

    def invoke(self, ctx, args) -> ToolResult:
        name = (args or {}).get("name") or ""
        if not name.strip():
            return ToolResult.error("missing required argument: name")
        return ToolResult.ok("Hello, %s! (from Python)" % name)


class NoteTool(Tool):
    def spec(self) -> ToolSpec:
        return ToolSpec(name="save_note", description="Save a note (write, needs approval).",
                        parameters={"type": "object",
                                    "properties": {"text": {"type": "string"}},
                                    "required": ["text"]},
                        side_effect="write", timeout_ms=5000)

    def invoke(self, ctx, args) -> ToolResult:
        text = (args or {}).get("text") or ""
        # 幂等键由基座透传：有副作用的工具用它避免恢复后重复执行。
        return ToolResult.ok("saved note: %s (key=%s)" % (text, ctx.idempotency_key))
