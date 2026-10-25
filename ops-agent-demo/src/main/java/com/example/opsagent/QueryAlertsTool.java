package com.example.opsagent;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.SideEffect;
import com.agentkit.sdk.model.ToolResult;
import com.agentkit.sdk.model.ToolSpec;
import com.agentkit.sdk.spi.Tool;
import com.fasterxml.jackson.databind.JsonNode;

/**
 * 场景工具:查询当前系统告警(只读,模拟监控系统 API)。
 */
public final class QueryAlertsTool implements Tool {
    @Override
    public ToolSpec spec() {
        return new ToolSpec("query_alerts",
                "Query current system alerts from the monitoring system. Read-only.",
                Json.obj("type", "object",
                         "properties", Json.obj("scope", Json.obj("type", "string"))),
                SideEffect.READ, 3000);
    }

    @Override
    public ToolResult invoke(CallContext ctx, JsonNode args) {
        String scope = args.path("scope").asText("all");
        // 真实场景这里调 Prometheus/Zabbix API;演示返回确定数据
        return ToolResult.ok(
                "alerts(scope=" + scope + "): " +
                "[P2] api-gateway-1 CPU 87% (sustained 15m); " +
                "[P3] db-replica-0 disk 81%; " +
                "total=2 active");
    }
}
