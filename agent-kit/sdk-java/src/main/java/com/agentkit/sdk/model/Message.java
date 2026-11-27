package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;
import java.util.List;

public record Message(
        Role role,
        String content,
        @JsonProperty("tool_calls") List<ToolCall> toolCalls,
        @JsonProperty("tool_call_id") String toolCallId,
        /** 多模态/推理内容块；空表示纯文本。 */
        List<ContentPart> parts) {

    public Message {
        if (content == null) content = "";
        if (toolCalls == null) toolCalls = List.of();
        if (parts == null) parts = List.of();
    }

    /** 兼容旧调用方（纯文本消息）。 */
    public Message(Role role, String content, List<ToolCall> toolCalls, String toolCallId) {
        this(role, content, toolCalls, toolCallId, List.of());
    }

    public static Message assistant(String content) {
        return new Message(Role.ASSISTANT, content, List.of(), null, List.of());
    }

    public static Message assistantToolCalls(List<ToolCall> calls) {
        return new Message(Role.ASSISTANT, "", calls, null, List.of());
    }

    public static Message assistantToolCalls(List<ToolCall> calls, List<ContentPart> parts) {
        return new Message(Role.ASSISTANT, "", calls, null, parts);
    }
}
