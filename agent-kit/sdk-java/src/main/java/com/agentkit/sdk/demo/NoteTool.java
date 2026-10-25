package com.agentkit.sdk.demo;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.SideEffect;
import com.agentkit.sdk.model.ToolResult;
import com.agentkit.sdk.model.ToolSpec;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.spi.Tool;
import com.fasterxml.jackson.databind.JsonNode;

/**
 * 演示用的写类工具：副作用等级是 WRITE，所以基座的权限策略会"询问"，运行挂起等待入口审批。
 * 真实的写工具应当用 {@link CallContext#idempotencyKey()} 去重：恢复后同一次调用不会写两遍。
 */
public final class NoteTool implements Tool {
    @Override
    public ToolSpec spec() {
        try {
            JsonNode schema = Json.MAPPER.readTree(
                    "{\"type\":\"object\",\"properties\":{\"text\":{\"type\":\"string\"}},\"required\":[\"text\"]}");
            return new ToolSpec("save_note", "Save a note (writes state, needs approval).", schema, SideEffect.WRITE, 2000);
        } catch (Exception e) {
            throw new IllegalStateException(e);
        }
    }

    @Override
    public ToolResult invoke(CallContext ctx, JsonNode arguments) {
        String text = arguments.path("text").asText("");
        if (text.isBlank()) return ToolResult.error("missing required argument: text");
        return ToolResult.ok("saved note: " + text + " (key=" + ctx.idempotencyKey() + ")");
    }
}
