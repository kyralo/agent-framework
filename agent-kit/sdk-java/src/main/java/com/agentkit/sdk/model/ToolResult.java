package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;

public record ToolResult(String content, @JsonProperty("is_error") boolean isError) {

    public static ToolResult ok(String content) {
        return new ToolResult(content, false);
    }

    /** 错误以文本回传，模型能读懂并自我修正。 */
    public static ToolResult error(String content) {
        return new ToolResult(content, true);
    }
}
