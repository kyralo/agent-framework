#!/usr/bin/env python3
"""回归检查:hook 载荷里的中文预览必须按字符截断,不能按字节切片。

背景:引擎曾用 `&s[..120]` 构造 hook 载荷的 preview——字节偏移落在多字节
UTF-8 字符内部时 panic,会打掉整个基座进程。本脚本用「2 字节 ASCII 前缀 +
中文」构造超限内容(字符边界在 2+3k,字节 120 必落在字符内部),真实经过
after_run / after_llm / after_tool 三条路径,断言预览长度正确且基座存活。

用法:
    AGENT_KIT_BASE=core/target/debug/agent-kit python3 scripts/check_hook_cjk.py
不给 AGENT_KIT_BASE 时依次尝试 release / debug 产物。
"""
from __future__ import annotations

import os
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "sdk-python"))

from agentkit import (AgentKit, LlmResponse, Message, PluginRuntime,  # noqa: E402
                      ToolCall, ToolResult, ToolSpec)
from agentkit.spi import Hook, LlmProvider, Tool  # noqa: E402

LONG = "ab" + "中文长内容边界测试" * 30   # 302 字节,字节 120 落在字符内部
PLUGIN = "hook-cjk-check"

MANIFEST = f"""manifest_version = 1
protocol_version = 1

[limits]
total_steps = 8

[profiles.default]
max_steps = 6

[[layers.capability.llm.extensions]]
plugin = "{PLUGIN}"
mode = "replace"
required = true

[[layers.capability.tools.extensions]]
plugin = "{PLUGIN}"
mode = "add"
required = true

[[layers.policy.hooks.extensions]]
plugin = "{PLUGIN}"
mode = "intercept"
"""


class BigLlm(LlmProvider):
    def name(self) -> str:
        return "big-cjk"

    def complete(self, ctx, request):
        if any(m.role.value == "tool" for m in request.messages):
            return LlmResponse(Message.assistant(LONG))  # after_llm / after_run
        return LlmResponse(Message.assistant_tool_calls([ToolCall("c1", "big_cjk", {})]))


class BigTool(Tool):
    def spec(self) -> ToolSpec:
        return ToolSpec(name="big_cjk", description="返回超长中文", side_effect="read", timeout_ms=3000)

    def invoke(self, ctx, args) -> ToolResult:
        return ToolResult.ok(LONG)  # after_tool


class Recorder(Hook):
    def __init__(self):
        self.seen = {"run": [], "llm": [], "tool": []}

    def on_run(self, ctx, phase, input="", status="", steps=0, answer_preview=""):
        if phase == "after":
            self.seen["run"].append(answer_preview)

    def on_llm(self, ctx, phase, messages=None, tools=None, response_preview=""):
        if phase == "after":
            self.seen["llm"].append(response_preview)

    def on_tool(self, ctx, phase, tool, call_id, arguments=None, result_preview="", is_error=False):
        if phase == "after":
            self.seen["tool"].append(result_preview)


def resolve_base() -> str:
    # 必须在 chdir 到临时目录前解析成绝对路径
    if os.environ.get("AGENT_KIT_BASE"):
        return os.path.abspath(os.environ["AGENT_KIT_BASE"])
    for rel in ("core/target/release/agent-kit", "core/target/debug/agent-kit"):
        candidate = os.path.join(ROOT, rel)
        if os.access(candidate, os.X_OK):
            return candidate
    raise SystemExit("set AGENT_KIT_BASE=<agent-kit binary>")


def main() -> None:
    base = resolve_base()  # chdir 之前解析,保证相对路径可用
    rec = Recorder()
    plugin = PluginRuntime(PLUGIN, llm=BigLlm(), tools=[BigTool()], hooks=[rec])

    with tempfile.TemporaryDirectory(prefix="hook-cjk-") as tmp:
        manifest = os.path.join(tmp, "manifest.toml")
        with open(manifest, "w", encoding="utf-8") as f:
            f.write(MANIFEST)
        cwd = os.getcwd()
        os.chdir(tmp)  # 状态目录落在临时目录,不污染仓库
        try:
            with AgentKit(manifest=manifest, plugin=plugin, base=base).start() as kit:
                r = kit.run("触发超长中文")
                while r.suspended():
                    r = kit.resume(r.resume_token, True)
                assert r.finished(), f"run 未完成: {r.status}"
                status = kit.status()
        finally:
            os.chdir(cwd)

    assert status.get("status") == "ready", f"基座状态异常: {status}"
    assert len(LONG) > 200, len(LONG)
    # llm 的第一条响应是工具调用(空 content → preview 0 字符),属正确行为
    for key, want, allow_empty in (("run", 120, False), ("llm", 120, True), ("tool", 200, False)):
        got = [len(x) for x in rec.seen[key]]
        assert got, f"{key} hook 未触发"
        assert max(got) == want, f"{key} 截断长度错误: {got} != {want}"
        assert all(g == want or (allow_empty and g == 0) for g in got), f"{key} 异常长度: {got}"
        print(f"[hook {key}] calls={len(got)} preview_chars={got} want={want}")
    print("PASS: hook CJK preview 按字符截断,基座存活")


if __name__ == "__main__":
    main()
