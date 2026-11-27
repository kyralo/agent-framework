package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;

/** provider 上报的 token 用量明细。 */
public record Usage(
        @JsonProperty("prompt_tokens") long promptTokens,
        @JsonProperty("completion_tokens") long completionTokens,
        @JsonProperty("total_tokens") long totalTokens,
        @JsonProperty("cached_tokens") long cachedTokens) {
}
