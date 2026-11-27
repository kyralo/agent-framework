"""真实模型适配器工厂：把确定性 OpsLlm 换成 OpenAI / Anthropic / Gemini。

只做"选 provider + 构造 SDK 原生适配器"，不改变业务工具与审批语义。
"""
from __future__ import annotations

import os
from typing import Optional

from agentkit import AnthropicAdapter, GeminiAdapter, OpenAIAdapter


def _need_key(name: str) -> None:
    if not os.environ.get(name):
        raise SystemExit(
            "%s is not set. Set it, or use --provider openai with --base-url "
            "pointing at a local OpenAI-compatible server." % name
        )


def build_llm(provider: str, model: Optional[str] = None,
              base_url: Optional[str] = None):
    """按 provider 构造适配器；参数缺省走适配器自身的环境变量/默认值。"""
    p = provider.strip().lower()
    kwargs = {}
    if model:
        kwargs["model"] = model
    if base_url:
        kwargs["base_url"] = base_url

    if p == "openai":
        # OpenAI 兼容端点（OpenAI / Azure / Ollama / vLLM / 本地 mock）。
        # 有 base_url 时允许空 key（本地服务）；否则要求 OPENAI_API_KEY。
        if not base_url:
            _need_key("OPENAI_API_KEY")
        return OpenAIAdapter(**kwargs)
    if p == "anthropic":
        _need_key("ANTHROPIC_API_KEY")
        return AnthropicAdapter(**kwargs)
    if p == "gemini":
        if not (os.environ.get("GEMINI_API_KEY") or os.environ.get("GOOGLE_API_KEY")):
            raise SystemExit("GEMINI_API_KEY (or GOOGLE_API_KEY) is not set")
        return GeminiAdapter(**kwargs)
    raise SystemExit("unknown provider %r (expected openai|anthropic|gemini)" % provider)
