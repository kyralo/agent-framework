package com.agentkit.sdk.runtime;

import com.fasterxml.jackson.annotation.JsonProperty;
import com.fasterxml.jackson.databind.JsonNode;

/**
 * 一次运行（或恢复）的结果。
 *
 * @param status          finished / suspended / failed
 * @param answer          运行完成时的答案；挂起时为 null
 * @param events          这次调用期间基座发布的事件（JSON 数组，含子运行）
 * @param resumeToken     挂起时的恢复令牌，只能用一次
 * @param suspendedReason 挂起原因（例如哪个工具在等审批）
 */
public record RunResult(
        @JsonProperty("run_id") String runId,
        @JsonProperty("session_id") String sessionId,
        String status,
        String answer,
        int steps,
        JsonNode events,
        @JsonProperty("resume_token") String resumeToken,
        @JsonProperty("suspended_reason") String suspendedReason) {

    public boolean suspended() {
        return "suspended".equals(status);
    }

    public boolean finished() {
        return "finished".equals(status);
    }
}
