package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;
import java.util.List;

public record ToolResult(
        String content,
        @JsonProperty("is_error") boolean isError,
        /** 多模态工具结果（如截图/文档）；空表示纯文本。 */
        List<ContentPart> parts) {

    public ToolResult {
        if (parts == null) parts = List.of();
    }

    /** 兼容旧调用方（纯文本结果）。 */
    public ToolResult(String content, boolean isError) {
        this(content, isError, List.of());
    }

    public static ToolResult ok(String content) {
        return new ToolResult(content, false, List.of());
    }

    public static ToolResult okWithParts(String content, List<ContentPart> parts) {
        return new ToolResult(content, false, parts);
    }

    /** 错误以文本回传，模型能读懂并自我修正。 */
    public static ToolResult error(String content) {
        return new ToolResult(content, true, List.of());
    }
}
