package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;
import com.fasterxml.jackson.databind.JsonNode;

public record LlmResponse(
        Message message,
        /** provider 上报的 token 用量；0 表示未上报。 */
        @JsonProperty("total_tokens") long totalTokens,
        /** 明细用量；存在时引擎优先使用它。 */
        Usage usage,
        /** provider 的结束原因（stop/length/tool_calls/...）。 */
        @JsonProperty("finish_reason") String finishReason,
        /** adapter 已解析的结构化输出（可选；引擎也会从 content 解析）。 */
        JsonNode structured) {

    /** 兼容旧调用方（测试/示例里的假模型不报 usage）。 */
    public LlmResponse(Message message) {
        this(message, 0, null, null, null);
    }

    /** 兼容只报总量的旧调用方。 */
    public LlmResponse(Message message, long totalTokens) {
        this(message, totalTokens, null, null, null);
    }
}
