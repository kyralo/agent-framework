package com.agentkit.sdk.demo;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.SideEffect;
import com.agentkit.sdk.model.ToolResult;
import com.agentkit.sdk.model.ToolSpec;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.spi.Tool;
import com.fasterxml.jackson.databind.JsonNode;

/** 演示用的业务工具：一个只读的问候。 */
public final class GreetTool implements Tool {
    @Override
    public ToolSpec spec() {
        try {
            JsonNode schema = Json.MAPPER.readTree(
                    "{\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"}},\"required\":[\"name\"]}");
            return new ToolSpec("greet", "Greet someone by name (implemented in Java).", schema, SideEffect.READ, 2000);
        } catch (Exception e) {
            throw new IllegalStateException(e);
        }
    }

    @Override
    public ToolResult invoke(CallContext ctx, JsonNode arguments) {
        String who = arguments.path("name").asText("");
        if (who.isBlank()) return ToolResult.error("missing required argument: name");
        return ToolResult.ok("Hello, " + who + "! (from Java)");
    }
}
