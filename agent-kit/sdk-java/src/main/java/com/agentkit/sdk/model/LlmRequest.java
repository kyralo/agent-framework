package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;
import java.util.List;

public record LlmRequest(
        List<Message> messages,
        List<ToolSpec> tools,
        /** 引擎每步生成的独立状态栏；不进 messages，由 adapter 放到 system 尾部。 */
        @JsonProperty("status_bar") String statusBar,
        /** 采样参数；null 用 provider 默认值。 */
        ModelParams params,
        /** 结构化输出要求；引擎在最终答案上校验。 */
        @JsonProperty("response_format") ResponseFormat responseFormat) {

    public LlmRequest {
        if (messages == null) messages = List.of();
        if (tools == null) tools = List.of();
    }

    /** 兼容旧调用方（不关心状态栏/参数）。 */
    public LlmRequest(List<Message> messages, List<ToolSpec> tools) {
        this(messages, tools, null, null, null);
    }

    /** 兼容只传状态栏的旧调用方。 */
    public LlmRequest(List<Message> messages, List<ToolSpec> tools, String statusBar) {
        this(messages, tools, statusBar, null, null);
    }
}
