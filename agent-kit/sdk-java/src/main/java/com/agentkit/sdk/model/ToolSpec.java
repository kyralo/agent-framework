package com.agentkit.sdk.model;

import com.fasterxml.jackson.annotation.JsonProperty;
import com.fasterxml.jackson.databind.JsonNode;

public record ToolSpec(
        String name,
        String description,
        JsonNode parameters,
        @JsonProperty("side_effect") SideEffect sideEffect,
        @JsonProperty("timeout_ms") long timeoutMs) {

    public ToolSpec {
        if (description == null) description = "";
        if (sideEffect == null) sideEffect = SideEffect.READ;
        if (timeoutMs <= 0) timeoutMs = 5000;
    }
}
