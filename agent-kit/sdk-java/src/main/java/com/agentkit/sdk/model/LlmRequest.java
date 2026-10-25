package com.agentkit.sdk.model;

import java.util.List;

public record LlmRequest(List<Message> messages, List<ToolSpec> tools) {
    public LlmRequest {
        if (messages == null) messages = List.of();
        if (tools == null) tools = List.of();
    }
}
