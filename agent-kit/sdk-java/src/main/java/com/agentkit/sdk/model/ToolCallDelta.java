package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;

/** 工具调用流式分片：id/name 可能只在首片出现。 */
public record ToolCallDelta(
        int index,
        String id,
        String name,
        @JsonProperty("arguments_delta") String argumentsDelta) {
}
