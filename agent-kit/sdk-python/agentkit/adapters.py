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
    CallContext, ContentPart, LlmRequest, LlmResponse, Message, Role,
    ToolCallDelta, ToolSpec, Usage,
)
from agentkit.spi import DeltaEmitter, LlmProvider


def _with_status(messages: List[Dict[str, Any]], status_bar: Optional[str]) -> List[Dict[str, Any]]:
    """把引擎状态栏挂到 system 消息尾部；没有 system 就补一条。

    状态栏每步变化，不能塞进历史中段（会破坏 provider 的 prefix cache）。
    放在 system 末尾是"稳定前缀 + 动态后缀"的最小改动；支持 cache_control
    的 adapter 后续可把断点放在状态栏之前。
    """
    if not status_bar:
        return messages
    out = [dict(m) for m in messages]
    for m in out:
        if m.get("role") == "system":
            m["content"] = ((m.get("content") or "") + "\n\n" + status_bar).strip()
            return out
    out.insert(0, {"role": "system", "content": status_bar})
    return out


def _append_status(system: str, status_bar: Optional[str]) -> str:
    if not status_bar:
        return system
    return (system + "\n\n" + status_bar).strip() if system else status_bar


def _tool_choice(value: str) -> Any:
    return value if value in ("auto", "none", "required") else {
        "type": "function", "function": {"name": value}
    }


def _apply_openai_params(payload: Dict[str, Any], params: Any) -> None:
    if params is None:
        return
    if getattr(params, "temperature", None) is not None:
        payload["temperature"] = params.temperature
    if getattr(params, "top_p", None) is not None:
        payload["top_p"] = params.top_p
    if getattr(params, "max_tokens", None) is not None:
        payload["max_tokens"] = params.max_tokens
    stop = getattr(params, "stop", None)
    if stop:
        payload["stop"] = list(stop)
    choice = getattr(params, "tool_choice", None)
    if choice:
        payload["tool_choice"] = _tool_choice(choice)
    effort = getattr(params, "reasoning_effort", None)
    if effort:
        payload["reasoning_effort"] = effort
    parallel = getattr(params, "parallel_tool_calls", None)
    if parallel is not None:
        payload["parallel_tool_calls"] = parallel


def _apply_openai_response_format(payload: Dict[str, Any], fmt: Any) -> None:
    if fmt is None:
        return
    payload["response_format"] = {
        "type": "json_schema",
        "json_schema": {
            "name": getattr(fmt, "name", "output"),
            "schema": getattr(fmt, "schema", {}),
            "strict": bool(getattr(fmt, "strict", False)),
        },
    }


def _parse_structured(content: str, fmt: Any) -> Any:
    if fmt is None or not content:
        return None
    try:
        return json.loads(content)
    except (json.JSONDecodeError, TypeError):
        return None


def _apply_anthropic_params(payload: Dict[str, Any], params: Any) -> None:
    if params is None:
        return
    if getattr(params, "temperature", None) is not None:
        payload["temperature"] = params.temperature
    if getattr(params, "top_p", None) is not None:
        payload["top_p"] = params.top_p
    if getattr(params, "max_tokens", None) is not None:
        payload["max_tokens"] = params.max_tokens
    stop = getattr(params, "stop", None)
    if stop:
        payload["stop_sequences"] = list(stop)
    choice = getattr(params, "tool_choice", None)
    if choice:
        if choice == "auto":
            payload["tool_choice"] = {"type": "auto"}
        elif choice == "required":
            payload["tool_choice"] = {"type": "any"}
        elif choice not in ("none", "any"):
            payload["tool_choice"] = {"type": "tool", "name": choice}


def _append_schema_instruction(system: str, fmt: Any) -> str:
    if fmt is None:
        return system
    instruction = ("Respond with ONLY one JSON value matching this JSON Schema, "
                   "without markdown fences or commentary:\n"
                   + json.dumps(getattr(fmt, "schema", {}), ensure_ascii=False))
    return _append_status(system, instruction)


def _openai_usage(usage: Optional[Dict[str, Any]]) -> Optional[Usage]:
    if not isinstance(usage, dict):
        return None
    details = usage.get("prompt_tokens_details") or {}
    return Usage(
        prompt_tokens=int(usage.get("prompt_tokens") or 0),
        completion_tokens=int(usage.get("completion_tokens") or 0),
        total_tokens=int(usage.get("total_tokens") or 0),
        cached_tokens=int(details.get("cached_tokens") or 0),
    )


def _apply_gemini_params(payload: Dict[str, Any], params: Any) -> None:
    if params is None:
        return
    cfg = payload.setdefault("generationConfig", {})
    if getattr(params, "temperature", None) is not None:
        cfg["temperature"] = params.temperature
    if getattr(params, "top_p", None) is not None:
        cfg["topP"] = params.top_p
    if getattr(params, "max_tokens", None) is not None:
        cfg["maxOutputTokens"] = params.max_tokens
    stop = getattr(params, "stop", None)
    if stop:
        cfg["stopSequences"] = list(stop)
    choice = getattr(params, "tool_choice", None)
    if choice:
        mode = "AUTO" if choice == "auto" else "NONE" if choice == "none" else "ANY"
        tool_cfg: Dict[str, Any] = {"mode": mode}
        if choice not in ("auto", "none", "required", "any"):
            tool_cfg["allowedFunctionNames"] = [choice]
        payload["toolConfig"] = {"functionCallingConfig": tool_cfg}
    if not cfg:
        payload.pop("generationConfig", None)


def _apply_gemini_response_format(payload: Dict[str, Any], fmt: Any) -> None:
    if fmt is None:
        return
    cfg = payload.setdefault("generationConfig", {})
    cfg["responseMimeType"] = "application/json"
    cfg["responseSchema"] = getattr(fmt, "schema", {})


def _gemini_usage(usage: Optional[Dict[str, Any]]) -> Optional[Usage]:
    if not isinstance(usage, dict):
        return None
    return Usage(
        prompt_tokens=int(usage.get("promptTokenCount") or 0),
        completion_tokens=int(usage.get("candidatesTokenCount") or 0),
        total_tokens=int(usage.get("totalTokenCount") or 0),
        cached_tokens=int(usage.get("cachedContentTokenCount") or 0),
    )


def _anthropic_usage(usage: Optional[Dict[str, Any]]) -> Optional[Usage]:
    if not isinstance(usage, dict):
        return None
    prompt = int(usage.get("input_tokens") or 0)
    completion = int(usage.get("output_tokens") or 0)
    cached = int(usage.get("cache_read_input_tokens") or 0) + int(usage.get("cache_creation_input_tokens") or 0)
    return Usage(prompt_tokens=prompt, completion_tokens=completion,
                 total_tokens=prompt + completion, cached_tokens=cached)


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
            parts = getattr(m, "parts", None) or []
            if m.role is Role.SYSTEM:
                out.append({"role": "system", "content": m.content})
            elif m.role is Role.USER:
                content: Any = m.content
                if parts:
                    blocks = []
                    for p in parts:
                        if p.type == "text":
                            blocks.append({"type": "text", "text": p.text or ""})
                        elif p.type == "image":
                            blocks.append({"type": "image_url", "image_url": {
                                "url": f"data:{p.mime or 'image/png'};base64,{p.data or ''}",
                                "detail": p.detail or "auto",
                            }})
                        elif p.type == "document":
                            blocks.append({"type": "text", "text": f"[document {p.name or p.mime}]"})
                        elif p.type == "audio":
                            blocks.append({"type": "text", "text": f"[audio {p.mime}]"})
                    if blocks:
                        content = blocks
                out.append({"role": "user", "content": content})
            elif m.role is Role.ASSISTANT:
                obj: Dict[str, Any] = {"role": "assistant", "content": m.content or None}
                if m.tool_calls:
                    obj["tool_calls"] = [
                        {
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": json.dumps(tc.arguments) if tc.arguments else "{}",
                            },
                        }
                        for tc in m.tool_calls
                    ]
                reasoning = "".join(p.text or "" for p in parts if p.type == "reasoning")
                if reasoning:
                    obj["reasoning_content"] = reasoning
                out.append(obj)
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
        content = choice.get("content") or ""
        if isinstance(content, list):
            content = "".join(
                p.get("text") or "" for p in content if isinstance(p, dict) and p.get("type") == "text"
            )
        reasoning = choice.get("reasoning_content") or choice.get("reasoning") or ""
        parts: List[ContentPart] = []
        if reasoning:
            parts.append(ContentPart.reasoning(str(reasoning)))
        if content:
            parts.append(ContentPart.text_part(content))
        msg = Message(role=Role.ASSISTANT, content=content, parts=parts)
        if parsed_calls:
            msg = Message(role=Role.ASSISTANT, content=content, tool_calls=parsed_calls, parts=parts)
        if not parts:
            msg = Message(role=Role.ASSISTANT, content=content)
        # 记录 token 用量；同时回传给引擎（LlmUsage 事件/成本预算依赖它）
        usage = _openai_usage(body.get("usage"))
        total_tokens = usage.total_tokens if usage else 0
        self._total_tokens += total_tokens
        self._call_count += 1
        finish_reason = body["choices"][0].get("finish_reason")
        return LlmResponse(message=msg, total_tokens=total_tokens, usage=usage,
                           finish_reason=finish_reason)

    # ---- HTTP 调用（带重试） ----

    def _post(self, payload: Dict, stream: bool = False, deltas: Any = None) -> Any:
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
                    return self._parse_sse(resp, deltas)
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

    def _parse_sse(self, resp, deltas: Any = None) -> Any:
        """解析 SSE 流，收集增量文本/推理/工具调用与 usage，并实时发出分片。"""
        text_parts: List[str] = []
        reasoning_parts: List[str] = []
        tool_calls: Dict[int, Dict] = {}  # index -> {id, name, arguments}
        usage_obj: Optional[Usage] = None
        finish_reason: Optional[str] = None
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
            if chunk.get("usage"):
                usage_obj = _openai_usage(chunk["usage"])
            choices = chunk.get("choices") or []
            if choices and choices[0].get("finish_reason"):
                finish_reason = choices[0]["finish_reason"]
            delta = choices[0].get("delta", {}) if choices else {}
            if delta.get("content"):
                piece = delta["content"]
                text_parts.append(piece)
                if deltas is not None:
                    deltas.text(piece)
            reasoning_piece = delta.get("reasoning_content") or delta.get("reasoning")
            if reasoning_piece:
                reasoning_parts.append(reasoning_piece)
                if deltas is not None:
                    deltas.reasoning(reasoning_piece)
            for tc in delta.get("tool_calls") or []:
                idx = tc.get("index", 0)
                if idx not in tool_calls:
                    tool_calls[idx] = {"id": "", "name": "", "arguments": ""}
                tc_id = tc.get("id")
                tc_name = tc.get("function", {}).get("name")
                arg_piece = tc.get("function", {}).get("arguments") or ""
                if tc_id:
                    tool_calls[idx]["id"] = tc_id
                if tc_name:
                    tool_calls[idx]["name"] = tc_name
                if arg_piece:
                    tool_calls[idx]["arguments"] += arg_piece
                if deltas is not None and (tc_id or tc_name or arg_piece):
                    deltas.tool_call(ToolCallDelta(index=idx, id=tc_id, name=tc_name,
                                                  arguments_delta=arg_piece))
        # 构造响应
        content = "".join(text_parts)
        parts: List[ContentPart] = []
        if reasoning_parts:
            parts.append(ContentPart.reasoning("".join(reasoning_parts)))
        if content:
            parts.append(ContentPart.text_part(content))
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
            msg = Message(role=Role.ASSISTANT, content=content, tool_calls=calls, parts=parts)
        else:
            msg = Message(role=Role.ASSISTANT, content=content, parts=parts)
        self._call_count += 1
        total_tokens = usage_obj.total_tokens if usage_obj else 0
        self._total_tokens += total_tokens
        return LlmResponse(message=msg, total_tokens=total_tokens, usage=usage_obj,
                           finish_reason=finish_reason)

    # ---- LlmProvider 接口 ----

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        payload = {
            "model": self.model,
            "messages": _with_status(
                self._to_openai_messages(request.messages, request.tools), getattr(request, "status_bar", None)),
        }
        if request.tools:
            payload["tools"] = self._to_openai_tools(request.tools)
        _apply_openai_params(payload, getattr(request, "params", None))
        _apply_openai_response_format(payload, getattr(request, "response_format", None))
        body = self._post(payload, stream=False)
        resp = self._parse_response(body)
        resp.structured = _parse_structured(resp.message.content, getattr(request, "response_format", None))
        return resp

    def complete_stream(self, ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter) -> LlmResponse:
        """流式调用：增量文本经 deltas 发出，最终返回完整消息。"""
        payload = {
            "model": self.model,
            "messages": _with_status(
                self._to_openai_messages(request.messages, request.tools), getattr(request, "status_bar", None)),
            "stream": True,
            # OpenAI 默认不在流式响应里回 usage；显式请求后末尾 chunk 带 usage。
            "stream_options": {"include_usage": True},
        }
        if request.tools:
            payload["tools"] = self._to_openai_tools(request.tools)
        _apply_openai_params(payload, getattr(request, "params", None))
        _apply_openai_response_format(payload, getattr(request, "response_format", None))
        resp = self._post(payload, stream=True, deltas=deltas)
        resp.structured = _parse_structured(resp.message.content, getattr(request, "response_format", None))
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

        def part_blocks(parts: List[ContentPart], role: str) -> List[Dict[str, Any]]:
            blocks: List[Dict[str, Any]] = []
            for p in parts:
                if p.type == "text" and p.text:
                    blocks.append({"type": "text", "text": p.text})
                elif p.type == "image":
                    blocks.append({"type": "image", "source": {
                        "type": "base64", "media_type": p.mime or "image/png", "data": p.data or "",
                    }})
                elif p.type == "document":
                    blocks.append({"type": "document", "source": {
                        "type": "base64", "media_type": p.mime or "application/pdf", "data": p.data or "",
                    }, "title": p.name or "document"})
                elif p.type == "reasoning" and role == "assistant":
                    block: Dict[str, Any] = {"type": "thinking", "thinking": p.text or ""}
                    if p.signature:
                        block["signature"] = p.signature
                    blocks.append(block)
            return blocks

        for m in messages:
            parts = getattr(m, "parts", None) or []
            if m.role is Role.SYSTEM:
                if m.content:
                    system_parts.append(m.content)
            elif m.role is Role.USER:
                blocks = part_blocks(parts, "user")
                push("user", blocks or [{"type": "text", "text": m.content}])
            elif m.role is Role.ASSISTANT:
                blocks = part_blocks(parts, "assistant")
                if m.content and not any(b.get("type") == "text" for b in blocks):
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
                blocks = part_blocks(parts, "user")
                push("user", [{
                    "type": "tool_result",
                    "tool_use_id": m.tool_call_id or "",
                    "content": blocks or m.content,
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
        parts: List[ContentPart] = []
        calls: List[ToolCall] = []
        for block in body.get("content") or []:
            if block.get("type") == "text":
                text_parts.append(block.get("text") or "")
            elif block.get("type") == "thinking":
                parts.append(ContentPart.reasoning(block.get("thinking") or "",
                                                   block.get("signature")))
            elif block.get("type") == "tool_use":
                calls.append(ToolCall(id=block.get("id", ""), name=block.get("name", ""),
                                      arguments=block.get("input") or {}))
        content = "".join(text_parts)
        if parts:
            if content:
                parts.append(ContentPart.text_part(content))
            msg = Message(role=Role.ASSISTANT, content=content, tool_calls=calls, parts=parts)
        else:
            msg = Message(role=Role.ASSISTANT, content=content, tool_calls=calls)
        usage = _anthropic_usage(body.get("usage"))
        total_tokens = usage.total_tokens if usage else 0
        self._total_tokens += total_tokens
        self._call_count += 1
        return LlmResponse(message=msg, total_tokens=total_tokens, usage=usage,
                           finish_reason=body.get("stop_reason"))

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        system, messages = self._to_anthropic_messages(request.messages)
        payload: Dict[str, Any] = {
            "model": self.model,
            "max_tokens": self.max_tokens,
            "messages": messages,
        }
        system = _append_status(system, getattr(request, "status_bar", None))
        system = _append_schema_instruction(system, getattr(request, "response_format", None))
        if system:
            payload["system"] = system
        if request.tools:
            payload["tools"] = self._to_anthropic_tools(request.tools)
        _apply_anthropic_params(payload, getattr(request, "params", None))
        body = _post_json(f"{self.base_url}/messages", self._headers(), payload,
                          self.timeout, self.max_retries, self.retry_backoff)
        resp = self._parse_response(body)
        resp.structured = _parse_structured(resp.message.content, getattr(request, "response_format", None))
        return resp

    def complete_stream(self, ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter) -> LlmResponse:
        from agentkit.models import ToolCall
        system, messages = self._to_anthropic_messages(request.messages)
        payload: Dict[str, Any] = {
            "model": self.model,
            "max_tokens": self.max_tokens,
            "messages": messages,
            "stream": True,
        }
        system = _append_status(system, getattr(request, "status_bar", None))
        system = _append_schema_instruction(system, getattr(request, "response_format", None))
        if system:
            payload["system"] = system
        if request.tools:
            payload["tools"] = self._to_anthropic_tools(request.tools)
        _apply_anthropic_params(payload, getattr(request, "params", None))
        resp = _post_json(f"{self.base_url}/messages", self._headers(), payload,
                          self.timeout, self.max_retries, self.retry_backoff, stream=True)
        text_parts: List[str] = []
        blocks: Dict[int, Dict[str, Any]] = {}
        thinking: Dict[int, Dict[str, str]] = {}
        prompt_tokens = 0
        completion_tokens = 0
        cached_tokens = 0
        finish_reason: Optional[str] = None
        for event in _sse_json(resp):
            etype = event.get("type")
            if etype == "message_start":
                usage = (event.get("message") or {}).get("usage") or {}
                parsed = _anthropic_usage(usage)
                if parsed:
                    prompt_tokens = parsed.prompt_tokens
                    cached_tokens = parsed.cached_tokens
            elif etype == "message_delta":
                usage = event.get("usage") or {}
                completion_tokens = int(usage.get("output_tokens") or completion_tokens)
                finish_reason = (event.get("delta") or {}).get("stop_reason") or finish_reason
            elif etype == "content_block_start":
                idx = event.get("index", 0)
                block = event.get("content_block") or {}
                if block.get("type") == "tool_use":
                    blocks[idx] = {"id": block.get("id", ""), "name": block.get("name", ""),
                                   "json": ""}
                    deltas.tool_call(ToolCallDelta(index=idx, id=block.get("id"),
                                                   name=block.get("name"),
                                                   arguments_delta=""))
                elif block.get("type") == "thinking":
                    thinking[idx] = {"text": block.get("thinking") or "",
                                     "signature": block.get("signature") or ""}
            elif etype == "content_block_delta":
                delta = event.get("delta") or {}
                idx = event.get("index", 0)
                if delta.get("type") == "text_delta" and delta.get("text"):
                    text_parts.append(delta["text"])
                    deltas.text(delta["text"])
                elif delta.get("type") == "thinking_delta" and delta.get("thinking"):
                    entry = thinking.setdefault(idx, {"text": "", "signature": ""})
                    entry["text"] += delta["thinking"]
                    deltas.reasoning(delta["thinking"])
                elif delta.get("type") == "signature_delta":
                    entry = thinking.setdefault(idx, {"text": "", "signature": ""})
                    entry["signature"] += delta.get("signature") or ""
                elif delta.get("type") == "input_json_delta":
                    blocks.setdefault(idx, {"id": "", "name": "", "json": ""})
                    partial = delta.get("partial_json") or ""
                    blocks[idx]["json"] += partial
                    if partial:
                        deltas.tool_call(ToolCallDelta(index=idx, arguments_delta=partial))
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
        total_tokens = prompt_tokens + completion_tokens
        self._total_tokens += total_tokens
        usage = Usage(prompt_tokens=prompt_tokens, completion_tokens=completion_tokens,
                      total_tokens=total_tokens, cached_tokens=cached_tokens)
        content = "".join(text_parts)
        parts: List[ContentPart] = []
        for idx in sorted(thinking):
            entry = thinking[idx]
            if entry["text"]:
                parts.append(ContentPart.reasoning(entry["text"], entry["signature"] or None))
        if content:
            parts.append(ContentPart.text_part(content))
        if calls:
            msg = Message(role=Role.ASSISTANT, content=content, tool_calls=calls, parts=parts)
        elif parts:
            msg = Message(role=Role.ASSISTANT, content=content, parts=parts)
        else:
            msg = Message(role=Role.ASSISTANT, content=content)
        resp = LlmResponse(message=msg, total_tokens=total_tokens, usage=usage,
                           finish_reason=finish_reason)
        resp.structured = _parse_structured(content, getattr(request, "response_format", None))
        return resp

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
        def part_to_gemini(p: ContentPart) -> Optional[Dict[str, Any]]:
            if p.type == "text" and p.text:
                return {"text": p.text}
            if p.type in ("image", "document", "audio"):
                return {"inlineData": {"mimeType": p.mime or "application/octet-stream",
                                       "data": p.data or ""}}
            if p.type == "reasoning":
                part: Dict[str, Any] = {"text": p.text or "", "thought": True}
                if p.signature:
                    part["thoughtSignature"] = p.signature
                return part
            return None

        for m in messages:
            if m.role is Role.SYSTEM:
                if m.content:
                    system_parts.append(m.content)
                continue
            if m.role is Role.USER:
                parts = [x for x in (part_to_gemini(p) for p in (getattr(m, "parts", None) or [])) if x]
                contents.append({"role": "user", "parts": parts or [{"text": m.content}]})
            elif m.role is Role.ASSISTANT:
                parts = [x for x in (part_to_gemini(p) for p in (getattr(m, "parts", None) or [])) if x]
                if m.content and not any("text" in p for p in parts):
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
        system = _append_status(system, getattr(request, "status_bar", None))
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
        _apply_gemini_params(payload, getattr(request, "params", None))
        _apply_gemini_response_format(payload, getattr(request, "response_format", None))
        return payload

    def _parse_response(self, body: Dict) -> LlmResponse:
        from agentkit.models import ToolCall
        candidate = (body.get("candidates") or [{}])[0]
        parts = (candidate.get("content") or {}).get("parts") or []
        text_parts: List[str] = []
        content_parts: List[ContentPart] = []
        calls: List[ToolCall] = []
        for i, part in enumerate(parts):
            if part.get("thought") or part.get("thoughtSignature"):
                content_parts.append(ContentPart.reasoning(part.get("text") or "",
                                                          part.get("thoughtSignature")))
            elif part.get("text"):
                text_parts.append(part["text"])
            fc = part.get("functionCall")
            if fc:
                calls.append(ToolCall(id=f"gemini-call-{i}", name=fc.get("name", ""),
                                      arguments=fc.get("args") or {}))
        content = "".join(text_parts)
        if content:
            content_parts.append(ContentPart.text_part(content))
        if calls:
            msg = Message(role=Role.ASSISTANT, content=content, tool_calls=calls, parts=content_parts)
        elif content_parts:
            msg = Message(role=Role.ASSISTANT, content=content, parts=content_parts)
        else:
            msg = Message(role=Role.ASSISTANT, content=content)
        usage = _gemini_usage(body.get("usageMetadata"))
        total_tokens = usage.total_tokens if usage else 0
        self._total_tokens += total_tokens
        self._call_count += 1
        return LlmResponse(message=msg, total_tokens=total_tokens, usage=usage,
                           finish_reason=candidate.get("finishReason"))

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        url = f"{self.base_url}/models/{self.model}:generateContent"
        body = _post_json(url, self._headers(), self._payload(request, False),
                          self.timeout, self.max_retries, self.retry_backoff)
        resp = self._parse_response(body)
        resp.structured = _parse_structured(resp.message.content, getattr(request, "response_format", None))
        return resp

    def complete_stream(self, ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter) -> LlmResponse:
        from agentkit.models import ToolCall
        url = f"{self.base_url}/models/{self.model}:streamGenerateContent?alt=sse"
        resp = _post_json(url, self._headers(), self._payload(request, True),
                          self.timeout, self.max_retries, self.retry_backoff, stream=True)
        text_parts: List[str] = []
        content_parts: List[ContentPart] = []
        calls: List[ToolCall] = []
        usage_obj: Optional[Usage] = None
        finish_reason: Optional[str] = None
        for chunk in _sse_json(resp):
            parsed = _gemini_usage(chunk.get("usageMetadata"))
            if parsed:
                usage_obj = parsed
            candidate = (chunk.get("candidates") or [{}])[0]
            finish_reason = candidate.get("finishReason") or finish_reason
            for part in (candidate.get("content") or {}).get("parts") or []:
                if part.get("thought") or part.get("thoughtSignature"):
                    text = part.get("text") or ""
                    content_parts.append(ContentPart.reasoning(text, part.get("thoughtSignature")))
                    if text:
                        deltas.reasoning(text)
                elif part.get("text"):
                    text_parts.append(part["text"])
                    deltas.text(part["text"])
                fc = part.get("functionCall")
                if fc:
                    idx = len(calls)
                    calls.append(ToolCall(id=f"gemini-call-{idx}", name=fc.get("name", ""),
                                          arguments=fc.get("args") or {}))
                    deltas.tool_call(ToolCallDelta(
                        index=idx, id=f"gemini-call-{idx}", name=fc.get("name"),
                        arguments_delta=json.dumps(fc.get("args") or {})))
        content = "".join(text_parts)
        if content:
            content_parts.append(ContentPart.text_part(content))
        self._call_count += 1
        total_tokens = usage_obj.total_tokens if usage_obj else 0
        self._total_tokens += total_tokens
        if calls:
            msg = Message(role=Role.ASSISTANT, content=content, tool_calls=calls, parts=content_parts)
        elif content_parts:
            msg = Message(role=Role.ASSISTANT, content=content, parts=content_parts)
        else:
            msg = Message(role=Role.ASSISTANT, content=content)
        resp = LlmResponse(message=msg, total_tokens=total_tokens, usage=usage_obj,
                           finish_reason=finish_reason)
        resp.structured = _parse_structured(content, getattr(request, "response_format", None))
        return resp

    @property
    def total_tokens(self) -> int:
        return self._total_tokens

    @property
    def call_count(self) -> int:
        return self._call_count
