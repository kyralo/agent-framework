"""Agent Kit 的 Python 对外扩展层。

- protocol: 帧编解码与 Envelope（与 Rust 侧一一对应）
- models:   共享数据模型（snake_case 即线上字段名）
- spi:      抽象接口（LlmProvider / Tool / DeltaEmitter）
- runtime:  PluginRuntime（插件连接：握手、多路复用、取消、流式）
- entry:    AgentKit（启动入口：拉起基座）+ ControlClient + RunResult
"""

from .entry import AgentException, AgentKit, ControlClient, RunResult
from .models import (CallCancelled, CallContext, ContentPart, LlmRequest, LlmResponse, Message,
                     ModelParams, ResponseFormat, Role, ToolCall, ToolCallDelta, ToolResult, ToolSpec, Usage)
from .protocol import Envelope, ErrorBody, Kind
from .runtime import PluginRuntime
from .spi import DeltaEmitter, Guardrail, LlmProvider, Tool
from .adapters import AnthropicAdapter, GeminiAdapter, OpenAIAdapter

__all__ = [
    "AgentException", "AgentKit", "ControlClient", "RunResult",
    "CallCancelled", "CallContext", "ContentPart", "LlmRequest", "LlmResponse", "Message",
    "ModelParams", "ResponseFormat", "Role", "ToolCall", "ToolCallDelta", "ToolResult", "ToolSpec", "Usage",
    "Envelope", "ErrorBody", "Kind",
    "PluginRuntime", "DeltaEmitter", "Guardrail", "LlmProvider", "Tool",
    "OpenAIAdapter", "AnthropicAdapter", "GeminiAdapter",
]
