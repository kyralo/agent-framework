package com.agentkit.sdk.model;

import com.fasterxml.jackson.databind.JsonNode;

/** 结构化输出要求：引擎按 schema 校验最终答案。 */
public record ResponseFormat(String name, JsonNode schema, boolean strict) {
}
