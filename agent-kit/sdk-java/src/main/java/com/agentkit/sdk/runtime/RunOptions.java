package com.agentkit.sdk.runtime;

/**
 * 一次运行的可选项。
 *
 * @param profile   清单里的 profile 名；null 表示 default
 * @param sessionId 接入已有会话（外循环把多个根运行放在同一会话里，共享草稿区）；null 表示新会话
 */
public record RunOptions(String profile, String sessionId, java.util.List<String> roles) {
    public static RunOptions none() {
        return new RunOptions(null, null, null);
    }

    public static RunOptions profile(String profile) {
        return new RunOptions(profile, null, null);
    }

    public static RunOptions inSession(String sessionId) {
        return new RunOptions(null, sessionId, null);
    }

    /** 以给定角色（RBAC）发起运行。 */
    public static RunOptions withRoles(java.util.List<String> roles) {
        return new RunOptions(null, null, roles);
    }
}
