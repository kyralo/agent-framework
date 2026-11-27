package com.agentkit.sdk.runtime;

/**
 * 一次运行的可选项。
 *
 * @param profile         清单里的 profile 名；null 表示 default
 * @param sessionId       接入已有会话（外循环把多个根运行放在同一会话里，共享草稿区）；null 表示新会话
 * @param roles           主体角色（RBAC）
 * @param continueSession 跨 run 续接会话历史（需 state_store 支持 session；默认 false）
 */
public record RunOptions(String profile, String sessionId, java.util.List<String> roles, boolean continueSession) {

    /** 兼容旧调用方（不续接会话）。 */
    public RunOptions(String profile, String sessionId, java.util.List<String> roles) {
        this(profile, sessionId, roles, false);
    }

    public static RunOptions none() {
        return new RunOptions(null, null, null, false);
    }

    public static RunOptions profile(String profile) {
        return new RunOptions(profile, null, null, false);
    }

    public static RunOptions inSession(String sessionId) {
        return new RunOptions(null, sessionId, null, false);
    }

    /** 续接指定会话的历史（下一次 run 会加载上一轮消息）。 */
    public static RunOptions continueSession(String sessionId) {
        return new RunOptions(null, sessionId, null, true);
    }

    /** 以给定角色（RBAC）发起运行。 */
    public static RunOptions withRoles(java.util.List<String> roles) {
        return new RunOptions(null, null, roles, false);
    }
}
