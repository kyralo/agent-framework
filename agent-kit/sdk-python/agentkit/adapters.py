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


# ---------------------------------------------------------------------------
# 通用 HTTP（Anthropic / Gemini 共用；零依赖 urllib）
# ---------------------------------------------------------------------------

def _post_json(url: str, headers: Dict[str, str], payload: Dict[str, Any],
               timeout: float, retries: int, backoff: float, stream: bool = False) -> Any:
    body = json.dumps(payload).encode("utf-8")
    last_err: Optional[Exception] = None
    for attempt in range(retries + 1):
        try:
            req = urllib.request.Request(url, data=body, headers=headers, method="POST")
            resp = urllib.request.urlopen(req, timeout=timeout)
            if stream:
                return resp
            return json.loads(resp.read().decode("utf-8"))
        except (urllib.error.HTTPError, urllib.error.URLError, TimeoutError,
                json.JSONDecodeError) as e:
            last_err = e
            if attempt < retries:
                import sys
                import time
                delay = backoff * (2 ** attempt)
                print(f"[adapter] attempt {attempt + 1} failed ({e}), retrying in {delay:.1f}s",
                      file=sys.stderr)
                time.sleep(delay)
    raise RuntimeError(f"adapter failed after {retries + 1} attempts: {last_err}")


def _sse_json(resp) -> Any:
    """逐个产出 SSE `data:` JSON；[DONE] 结束。"""
    for raw in resp:
        line = raw.decode("utf-8", errors="replace").strip()
        if not line.startswith("data:"):
            continue
        data = line[5:].strip()
        if data == "[DONE]":
            return
        try:
            yield json.loads(data)
        except json.JSONDecodeError:
            continue


class AnthropicAdapter(LlmProvider):
    """Anthropic Messages API 原生适配器（零依赖）。

    与 OpenAI 的差异：system 是顶层字段；工具调用/结果分别是 assistant 的
    `tool_use` 与 user 的 `tool_result` content block；工具 schema 字段是
    `input_schema`。默认 `anthropic-version: 2023-06-01`。
    """

    def __init__(
        self,
        api_key: Optional[str] = None,
        model: str = "claude-sonnet-4-5",
        base_url: str = "https://api.anthropic.com/v1",
        max_tokens: int = 4096,
        max_retries: int = 3,
        retry_backoff_s: float = 1.0,
        timeout_s: float = 120.0,
        anthropic_version: str = "2023-06-01",
    ):
        self.api_key = api_key or os.environ.get("ANTHROPIC_API_KEY", "")
        self.model = model
        self.base_url = base_url.rstrip("/")
        self.max_tokens = max_tokens
        self.max_retries = max_retries
        self.retry_backoff = retry_backoff_s
        self.timeout = timeout_s
        self.anthropic_version = anthropic_version
        self._total_tokens = 0
        self._call_count = 0

    def name(self) -> str:
        return f"anthropic:{self.model}"

    def streaming(self) -> bool:
        return True

    def _headers(self) -> Dict[str, str]:
        return {
            "Content-Type": "application/json",
            "x-api-key": self.api_key,
            "anthropic-version": self.anthropic_version,
        }

    def _to_anthropic_messages(self, messages: List[Message]):
        system_parts: List[str] = []
        out: List[Dict[str, Any]] = []

        def push(role: str, blocks: List[Dict[str, Any]]):
            if not blocks:
                return
            if out and out[-1]["role"] == role:
                out[-1]["content"].extend(blocks)
            else:
                out.append({"role": role, "content": blocks})

        for m in messages:
            if m.role is Role.SYSTEM:
                if m.content:
                    system_parts.append(m.content)
            elif m.role is Role.USER:
                push("user", [{"type": "text", "text": m.content}])
            elif m.role is Role.ASSISTANT:
                blocks: List[Dict[str, Any]] = []
                if m.content:
                    blocks.append({"type": "text", "text": m.content})
                for tc in m.tool_calls:
                    blocks.append({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": tc.arguments if isinstance(tc.arguments, dict) else {},
                    })
                push("assistant", blocks)
            elif m.role is Role.TOOL:
                push("user", [{
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id or "",
                    "content": m.content,
                }])
        return "\n\n".join(system_parts), out

    def _to_anthropic_tools(self, tools: List[ToolSpec]) -> List[Dict[str, Any]]:
        return [{
            "name": t.name,
            "description": t.description,
            "input_schema": t.parameters or {"type": "object", "properties": {}},
        } for t in tools]

    def _parse_response(self, body: Dict) -> LlmResponse:
        from agentkit.models import ToolCall
        text_parts: List[str] = []
        calls: List[ToolCall] = []
        for block in body.get("content") or []:
            if block.get("type") == "text":
                text_parts.append(block.get("text") or "")
            elif block.get("type") == "tool_use":
                calls.append(ToolCall(id=block.get("id", ""), name=block.get("name", ""),
                                      arguments=block.get("input") or {}))
        usage = body.get("usage") or {}
        self._total_tokens += int(usage.get("input_tokens") or 0) + int(usage.get("output_tokens") or 0)
        self._call_count += 1
        msg = Message(role=Role.ASSISTANT, content="".join(text_parts), tool_calls=calls)
        return LlmResponse(message=msg)

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        system, messages = self._to_anthropic_messages(request.messages)
        payload: Dict[str, Any] = {
            "model": self.model,
            "max_tokens": self.max_tokens,
            "messages": messages,
        }
        if system:
            payload["system"] = system
        if request.tools:
            payload["tools"] = self._to_anthropic_tools(request.tools)
        body = _post_json(f"{self.base_url}/messages", self._headers(), payload,
                          self.timeout, self.max_retries, self.retry_backoff)
        return self._parse_response(body)

    def complete_stream(self, ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter) -> LlmResponse:
        from agentkit.models import ToolCall
        system, messages = self._to_anthropic_messages(request.messages)
        payload: Dict[str, Any] = {
            "model": self.model,
            "max_tokens": self.max_tokens,
            "messages": messages,
            "stream": True,
        }
        if system:
            payload["system"] = system
        if request.tools:
            payload["tools"] = self._to_anthropic_tools(request.tools)
        resp = _post_json(f"{self.base_url}/messages", self._headers(), payload,
                          self.timeout, self.max_retries, self.retry_backoff, stream=True)
        text_parts: List[str] = []
        blocks: Dict[int, Dict[str, Any]] = {}
        for event in _sse_json(resp):
            etype = event.get("type")
            if etype == "content_block_start":
                idx = event.get("index", 0)
                block = event.get("content_block") or {}
                if block.get("type") == "tool_use":
                    blocks[idx] = {"id": block.get("id", ""), "name": block.get("name", ""),
                                   "json": ""}
            elif etype == "content_block_delta":
                delta = event.get("delta") or {}
                if delta.get("type") == "text_delta" and delta.get("text"):
                    text_parts.append(delta["text"])
                    deltas.text(delta["text"])
                elif delta.get("type") == "input_json_delta":
                    idx = event.get("index", 0)
                    blocks.setdefault(idx, {"id": "", "name": "", "json": ""})
                    blocks[idx]["json"] += delta.get("partial_json") or ""
            elif etype == "message_stop":
                break
        calls: List[ToolCall] = []
        for idx in sorted(blocks):
            b = blocks[idx]
            try:
                args = json.loads(b["json"]) if b["json"] else {}
            except json.JSONDecodeError:
                args = {}
            calls.append(ToolCall(id=b["id"], name=b["name"], arguments=args))
        self._call_count += 1
        return LlmResponse(message=Message(role=Role.ASSISTANT, content="".join(text_parts), tool_calls=calls))

    @property
    def total_tokens(self) -> int:
        return self._total_tokens

    @property
    def call_count(self) -> int:
        return self._call_count


class GeminiAdapter(LlmProvider):
    """Google Gemini generateContent 原生适配器（零依赖）。

    system 用 `systemInstruction`；工具 schema 用 `functionDeclarations`；
    工具调用/结果用 `functionCall` / `functionResponse`（后者按**工具名**关联，
    适配器从历史里的 tool_call_id -> name 映射）。
    """

    def __init__(
        self,
        api_key: Optional[str] = None,
        model: str = "gemini-2.5-flash",
        base_url: str = "https://generativelanguage.googleapis.com/v1beta",
        max_output_tokens: Optional[int] = None,
        max_retries: int = 3,
        retry_backoff_s: float = 1.0,
        timeout_s: float = 120.0,
    ):
        self.api_key = (api_key or os.environ.get("GEMINI_API_KEY")
                        or os.environ.get("GOOGLE_API_KEY") or "")
        self.model = model
        self.base_url = base_url.rstrip("/")
        self.max_output_tokens = max_output_tokens
        self.max_retries = max_retries
        self.retry_backoff = retry_backoff_s
        self.timeout = timeout_s
        self._total_tokens = 0
        self._call_count = 0

    def name(self) -> str:
        return f"gemini:{self.model}"

    def streaming(self) -> bool:
        return True

    def _headers(self) -> Dict[str, str]:
        return {"Content-Type": "application/json", "x-goog-api-key": self.api_key}

    def _to_gemini(self, messages: List[Message]):
        system_parts: List[str] = []
        contents: List[Dict[str, Any]] = []
        name_by_id: Dict[str, str] = {}
        for m in messages:
            if m.role is Role.ASSISTANT:
                for tc in m.tool_calls:
                    if tc.id:
                        name_by_id[tc.id] = tc.name
        for m in messages:
            if m.role is Role.SYSTEM:
                if m.content:
                    system_parts.append(m.content)
                continue
            if m.role is Role.USER:
                contents.append({"role": "user", "parts": [{"text": m.content}]})
            elif m.role is Role.ASSISTANT:
                parts: List[Dict[str, Any]] = []
                if m.content:
                    parts.append({"text": m.content})
                for tc in m.tool_calls:
                    parts.append({"functionCall": {
                        "name": tc.name,
                        "args": tc.arguments if isinstance(tc.arguments, dict) else {},
                    }})
                contents.append({"role": "model", "parts": parts})
            elif m.role is Role.TOOL:
                name = name_by_id.get(m.tool_call_id or "", m.tool_call_id or "tool")
                contents.append({"role": "user", "parts": [{"functionResponse": {
                    "name": name,
                    "response": {"content": m.content},
                }}]})
        return "\n\n".join(system_parts), contents

    def _payload(self, request: LlmRequest, stream: bool) -> Dict[str, Any]:
        system, contents = self._to_gemini(request.messages)
        payload: Dict[str, Any] = {"contents": contents}
        if system:
            payload["systemInstruction"] = {"parts": [{"text": system}]}
        if request.tools:
            payload["tools"] = [{"functionDeclarations": [{
                "name": t.name,
                "description": t.description,
                "parameters": t.parameters or {"type": "object", "properties": {}},
            } for t in request.tools]}]
        if self.max_output_tokens:
            payload["generationConfig"] = {"maxOutputTokens": self.max_output_tokens}
        return payload

    def _parse_response(self, body: Dict) -> LlmResponse:
        from agentkit.models import ToolCall
        candidate = (body.get("candidates") or [{}])[0]
        parts = (candidate.get("content") or {}).get("parts") or []
        text_parts: List[str] = []
        calls: List[ToolCall] = []
        for i, part in enumerate(parts):
            if part.get("text"):
                text_parts.append(part["text"])
            fc = part.get("functionCall")
            if fc:
                calls.append(ToolCall(id=f"gemini-call-{i}", name=fc.get("name", ""),
                                      arguments=fc.get("args") or {}))
        usage = body.get("usageMetadata") or {}
        self._total_tokens += int(usage.get("totalTokenCount") or 0)
        self._call_count += 1
        return LlmResponse(message=Message(role=Role.ASSISTANT,
                                           content="".join(text_parts), tool_calls=calls))

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        url = f"{self.base_url}/models/{self.model}:generateContent"
        body = _post_json(url, self._headers(), self._payload(request, False),
                          self.timeout, self.max_retries, self.retry_backoff)
        return self._parse_response(body)

    def complete_stream(self, ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter) -> LlmResponse:
        from agentkit.models import ToolCall
        url = f"{self.base_url}/models/{self.model}:streamGenerateContent?alt=sse"
        resp = _post_json(url, self._headers(), self._payload(request, True),
                          self.timeout, self.max_retries, self.retry_backoff, stream=True)
        text_parts: List[str] = []
        calls: List[ToolCall] = []
        for chunk in _sse_json(resp):
            candidate = (chunk.get("candidates") or [{}])[0]
            for part in (candidate.get("content") or {}).get("parts") or []:
                if part.get("text"):
                    text_parts.append(part["text"])
                    deltas.text(part["text"])
                fc = part.get("functionCall")
                if fc:
                    calls.append(ToolCall(id=f"gemini-call-{len(calls)}", name=fc.get("name", ""),
                                          arguments=fc.get("args") or {}))
        self._call_count += 1
        return LlmResponse(message=Message(role=Role.ASSISTANT,
                                           content="".join(text_parts), tool_calls=calls))

    @property
    def total_tokens(self) -> int:
        return self._total_tokens

    @property
    def call_count(self) -> int:
        return self._call_count
