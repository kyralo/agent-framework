package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;
import java.util.List;

/** 单次模型调用的采样参数；null/空表示用 provider 默认值。 */
public record ModelParams(
        Double temperature,
        @JsonProperty("top_p") Double topP,
        @JsonProperty("max_tokens") Integer maxTokens,
        List<String> stop,
        @JsonProperty("tool_choice") String toolChoice,
        @JsonProperty("reasoning_effort") String reasoningEffort,
        @JsonProperty("parallel_tool_calls") Boolean parallelToolCalls) {

    public ModelParams {
        if (stop == null) stop = List.of();
    }
}
