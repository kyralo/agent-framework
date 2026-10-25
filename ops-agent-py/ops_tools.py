"""场景工具:查询告警(只读)与执行命令(危险 → 引擎审批)。

与 Java 版 ops-agent-demo 语义一致:side_effect 决定权限走向,
timeout_ms 由引擎强制执行,invoke 可能被并发调用(同一步的只读工具)。
"""
from __future__ import annotations

from typing import Any

from agentkit import CallContext, Tool, ToolResult, ToolSpec


class QueryAlertsTool(Tool):
    """场景工具:查询当前系统告警(只读,模拟监控系统 API)。"""

    def spec(self) -> ToolSpec:
        return ToolSpec(
            name="query_alerts",
            description="Query current system alerts from the monitoring system. Read-only.",
            parameters={"type": "object",
                        "properties": {"scope": {"type": "string"}}},
            side_effect="read",
            timeout_ms=3000,
        )

    def invoke(self, ctx: CallContext, args: Any) -> ToolResult:
        scope = (args or {}).get("scope", "all")
        # 真实场景这里调 Prometheus/Zabbix API;演示返回确定数据
        return ToolResult.ok(
            "alerts(scope=%s): [P2] api-gateway-1 CPU 87%% (sustained 15m); "
            "[P3] db-replica-0 disk 81%%; total=2 active" % scope
        )


class RunCommandTool(Tool):
    """场景工具:执行运维命令(危险 → 引擎触发审批挂起)。

    生产环境应接堡垒机/作业平台,并用 ctx.idempotency_key 防重复执行;
    演示不真跑命令,但引擎的审批/预算/幂等语义完全一致。
    """

    def spec(self) -> ToolSpec:
        return ToolSpec(
            name="run_command",
            description=("Execute an ops command on the target host "
                         "(restart service, cleanup, etc). REQUIRES APPROVAL."),
            parameters={"type": "object",
                        "properties": {"command": {"type": "string"}},
                        "required": ["command"]},
            side_effect="dangerous",
            timeout_ms=30000,
        )

    def invoke(self, ctx: CallContext, args: Any) -> ToolResult:
        cmd = (args or {}).get("command", "")
        # ctx.idempotency_key = run_id:call_id,重试/恢复时引擎不会重复下发同键
        return ToolResult.ok("executed '%s' (idempotency=%s)" % (cmd, ctx.idempotency_key))
