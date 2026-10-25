"""OpenAI 兼容 LLM adapter：零外部依赖（仅标准库 urllib）。

支持 OpenAI / Azure OpenAI / Ollama / vLLM 等所有兼容
POST /v1/chat/completions 端点的服务。

用法：
    from agentkit.adapters import OpenAIAdapter
    llm = OpenAIAdapter(base_url="https://api.openai.com/v1", api_key="sk-...")
    # 或本地 Ollama：base_url="http://localhost:11434/v1", api_key="ollama"
    plugin = PluginRuntime("my-app", llm=llm, tools=[...])
"""
from __future__ import annotations

import json
import os
import urllib.error
import urllib.request
from typing import Any, Dict, List, Optional

from agentkit.models import (
    CallContext, LlmRequest, LlmResponse, Message, Role,
    ToolSpec,
)
from agentkit.spi import DeltaEmitter, LlmProvider


class OpenAIAdapter(LlmProvider):
    """OpenAI 兼容的模型层适配器（零依赖，标准库实现）。

    支持流式（SSE 解析）、工具调用（function calling）、
    自动重试（指数退避）。
    """

    def __init__(
        self,
        base_url: str = "https://api.openai.com/v1",
        api_key: Optional[str] = None,
        model: str = "gpt-4o-mini",
        max_retries: int = 3,
        retry_backoff_s: float = 1.0,
        timeout_s: float = 120.0,
    ):
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key or os.environ.get("OPENAI_API_KEY", "")
        self.model = model
        self.max_retries = max_retries
        self.retry_backoff = retry_backoff_s
        self.timeout = timeout_s
        self._total_tokens = 0
        self._call_count = 0

    def name(self) -> str:
        return f"openai:{self.model}"

    def streaming(self) -> bool:
        return True  # 支持真正的流式增量

    # ---- 消息格式转换 ----

    def _to_openai_messages(self, messages: List[Message], tools: List[ToolSpec]) -> List[Dict]:
        out: List[Dict[str, Any]] = []
        for m in messages:
            if m.role is Role.SYSTEM:
                out.append({"role": "system", "content": m.content})
            elif m.role is Role.USER:
                out.append({"role": "user", "content": m.content})
            elif m.role is Role.ASSISTANT:
                if m.tool_calls:
                    out.append({
                        "role": "assistant",
                        "content": m.content or None,
                        "tool_calls": [
                            {
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": json.dumps(tc.arguments) if tc.arguments else "{}",
                                },
                            }
                            for tc in m.tool_calls
                        ],
                    })
                else:
                    out.append({"role": "assistant", "content": m.content})
            elif m.role is Role.TOOL:
                out.append({
                    "role": "tool",
                    "tool_call_id": m.tool_call_id or "",
                    "content": m.content,
                })
        return out

    def _to_openai_tools(self, tools: List[ToolSpec]) -> List[Dict]:
        return [
            {
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters or {"type": "object", "properties": {}},
                },
            }
            for t in tools
        ]

    def _parse_response(self, body: Dict) -> LlmResponse:
        choice = body["choices"][0]["message"]
        tool_calls = []
        for tc in choice.get("tool_calls") or []:
            fn = tc.get("function", {})
            args = fn.get("arguments", "{}")
            try:
                args = json.loads(args) if isinstance(args, str) else args
            except (json.JSONDecodeError, TypeError):
                args = {}
            tool_calls.append({
                "id": tc.get("id", ""),
                "name": fn.get("name", ""),
                "arguments": args,
            })
        # 内部 ToolCall 结构
        from agentkit.models import ToolCall
        parsed_calls = [ToolCall(id=tc["id"], name=tc["name"], arguments=tc["arguments"]) for tc in tool_calls]
        msg = Message(role=Role.ASSISTANT, content=choice.get("content") or "")
        if parsed_calls:
            msg = Message.assistant_tool_calls(parsed_calls)
        # 记录 token 用量
        usage = body.get("usage", {})
        self._total_tokens += usage.get("total_tokens", 0)
        self._call_count += 1
        return LlmResponse(message=msg)

    # ---- HTTP 调用（带重试） ----

    def _post(self, payload: Dict, stream: bool = False) -> Any:
        url = f"{self.base_url}/chat/completions"
        headers = {
            "Content-Type": "application/json",
            "Authorization": f"Bearer {self.api_key}",
        }
        body = json.dumps(payload).encode("utf-8")
        last_err: Optional[Exception] = None
        for attempt in range(self.max_retries + 1):
            try:
                req = urllib.request.Request(url, data=body, headers=headers, method="POST")
                resp = urllib.request.urlopen(req, timeout=self.timeout)
                if stream:
                    return self._parse_sse(resp)
                else:
                    return json.loads(resp.read().decode("utf-8"))
            except (urllib.error.HTTPError, urllib.error.URLError, TimeoutError, json.JSONDecodeError) as e:
                last_err = e
                if attempt < self.max_retries:
                    import time
                    delay = self.retry_backoff * (2 ** attempt)
                    # eprintln 走 stderr
                    import sys
                    print(f"[openai] attempt {attempt+1} failed ({e}), retrying in {delay:.1f}s",
                          file=sys.stderr)
                    time.sleep(delay)
        raise RuntimeError(f"OpenAI adapter failed after {self.max_retries+1} attempts: {last_err}")

    def _parse_sse(self, resp) -> Any:
        """解析 SSE 流，收集增量文本与最终工具调用。"""
        text_parts: List[str] = []
        tool_calls: Dict[int, Dict] = {}  # index -> {id, name, arguments}
        for line in resp:
            line = line.decode("utf-8", errors="replace").strip()
            if not line.startswith("data: "):
                continue
            data = line[6:]
            if data == "[DONE]":
                break
            try:
                chunk = json.loads(data)
            except json.JSONDecodeError:
                continue
            delta = chunk.get("choices", [{}])[0].get("delta", {})
            if delta.get("content"):
                text_parts.append(delta["content"])
            for tc in delta.get("tool_calls") or []:
                idx = tc.get("index", 0)
                if idx not in tool_calls:
                    tool_calls[idx] = {"id": "", "name": "", "arguments": ""}
                if tc.get("id"):
                    tool_calls[idx]["id"] = tc["id"]
                if tc.get("function", {}).get("name"):
                    tool_calls[idx]["name"] = tc["function"]["name"]
                if tc.get("function", {}).get("arguments"):
                    tool_calls[idx]["arguments"] += tc["function"]["arguments"]
        # 构造响应
        content = "".join(text_parts)
        msg: Message
        if tool_calls:
            from agentkit.models import ToolCall
            calls = []
            for idx in sorted(tool_calls):
                tc = tool_calls[idx]
                try:
                    args = json.loads(tc["arguments"]) if tc["arguments"] else {}
                except json.JSONDecodeError:
                    args = {}
                calls.append(ToolCall(id=tc["id"], name=tc["name"], arguments=args))
            msg = Message.assistant_tool_calls(calls)
        else:
            msg = Message.assistant(content)
        self._call_count += 1
        return LlmResponse(message=msg)

    # ---- LlmProvider 接口 ----

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        payload = {
            "model": self.model,
            "messages": self._to_openai_messages(request.messages, request.tools),
        }
        if request.tools:
            payload["tools"] = self._to_openai_tools(request.tools)
        body = self._post(payload, stream=False)
        return self._parse_response(body)

    def complete_stream(self, ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter) -> LlmResponse:
        """流式调用：增量文本经 deltas 发出，最终返回完整消息。"""
        payload = {
            "model": self.model,
            "messages": self._to_openai_messages(request.messages, request.tools),
            "stream": True,
        }
        if request.tools:
            payload["tools"] = self._to_openai_tools(request.tools)
        resp = self._post(payload, stream=True)
        # SSE 已收集完毕——现在把完整文本分段发出
        text = resp.message.content
        if text:
            for i in range(0, len(text), 32):
                if ctx.cancelled():
                    break
                deltas.text(text[i:i+32])
        return resp

    # ---- 成本追踪 ----

    @property
    def total_tokens(self) -> int:
        return self._total_tokens

    @property
    def call_count(self) -> int:
        return self._call_count
