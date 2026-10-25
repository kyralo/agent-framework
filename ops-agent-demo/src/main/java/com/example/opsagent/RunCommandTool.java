package com.example.opsagent;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.SideEffect;
import com.agentkit.sdk.model.ToolResult;
import com.agentkit.sdk.model.ToolSpec;
import com.agentkit.sdk.spi.Tool;
import com.fasterxml.jackson.databind.JsonNode;

/**
 * 场景工具:执行运维命令(写/危险 → 引擎触发审批挂起)。
 *
 * 生产环境:这里应接堡垒机/作业平台,并用 ctx.idempotencyKey 防重复执行。
 * 演示环境:模拟执行(不真跑),但引擎的审批/预算/幂等语义完全一致。
 */
public final class RunCommandTool implements Tool {
    @Override
    public ToolSpec spec() {
        return new ToolSpec("run_command",
                "Execute an ops command on the target host (restart service, cleanup, etc). REQUIRES APPROVAL.",
                Json.obj("type", "object",
                         "properties", Json.obj("command", Json.obj("type", "string")),
                         "required", Json.obj("command")),
                SideEffect.DANGEROUS, 30_000);
    }

    @Override
    public ToolResult invoke(CallContext ctx, JsonNode args) {
        String cmd = args.path("command").asText("");
        // 真实场景禁止 echo 执行——这里演示,但幂等键照常透传:
        // ctx.idempotencyKey() = run_id:call_id,重试/恢复时引擎不会重复下发同键
        return ToolResult.ok("executed '" + cmd + "' (idempotency=" + ctx.idempotencyKey() + ")");
    }
}
