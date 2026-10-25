"""场景"模型":一个 LlmProvider 承载全部路由决策(真实产品中由提示词+真实模型承担)。

与 Java 版 OpsLlm 同语义:

    用户问"怎么做/是什么"   → retrieval_search 查运维知识库(RAG)
    用户问"当前告警/状态"   → query_alerts 工具(只读,直接执行)
    用户要"重启/清理"      → run_command 工具(危险 → 引擎触发审批挂起)
    "写入知识库: …"        → retrieval_add(演示引导:灌入运维手册)
    拿到工具结果           → 复述结论
"""
from __future__ import annotations

from typing import List

from agentkit import CallContext, LlmProvider, LlmRequest, LlmResponse, Message, Role, ToolCall

_KEYWORDS = ("JVM", "数据库", "网络", "磁盘", "发布")


def _last_non_system(msgs: List[Message]) -> str:
    """状态栏是最后一条 system 消息,跳过它取真实的最后一条。"""
    for m in reversed(msgs):
        if m.role is not Role.SYSTEM:
            return m.content
    return ""


def _extract_keyword(text: str) -> str:
    for kw in _KEYWORDS:
        if kw in text:
            return kw
    return "运维手册"


def _summarize(tool_output: str) -> str:
    return tool_output if len(tool_output) <= 150 else tool_output[:150] + "…"


class OpsLlm(LlmProvider):

    def name(self) -> str:
        return "ops-llm-py"

    def complete(self, ctx: CallContext, request: LlmRequest) -> LlmResponse:
        msgs = request.messages
        last = _last_non_system(msgs)

        # 有工具结果 → 基于观察作答(模型正常行为:综合工具输出)
        if any(m.role is Role.TOOL for m in msgs):
            return LlmResponse(Message.assistant("[结论] " + _summarize(last)))

        # 路由 0:知识库灌入(演示引导任务)
        if "写入知识库" in last:
            doc = last.split("写入知识库", 1)[1].lstrip(":: ").strip()
            return self._tool_call("kb-add", "retrieval_add",
                                   {"content": doc, "source": "ops-manual"})

        # 路由 1:状态查询 → 只读告警工具。
        # 必须排在知识问答之前:"当前有什么告警"同时含"什么"与"告警",场景词优先。
        if "告警" in last or "状态" in last or "监控" in last:
            return self._tool_call("al1", "query_alerts", {"scope": "all"})

        # 路由 2:知识问答 → RAG 检索
        if "怎么" in last or "什么" in last or "为何" in last:
            return self._tool_call("kb1", "retrieval_search",
                                   {"query": _extract_keyword(last), "top_k": 3})

        # 路由 3:危险操作 → run_command(dangerous,引擎触发审批)
        if "重启" in last or "清理" in last or "执行" in last:
            cmd = ("systemctl restart app" if "重启" in last
                   else "rm -rf /tmp/app-cache/*" if "清理" in last
                   else "echo noop")
            return self._tool_call("cmd1", "run_command", {"command": cmd})

        # 兜底:先查知识库
        return self._tool_call("kb0", "retrieval_search", {"query": last, "top_k": 3})

    @staticmethod
    def _tool_call(call_id: str, name: str, args: dict) -> LlmResponse:
        return LlmResponse(Message.assistant_tool_calls([ToolCall(call_id, name, args)]))
