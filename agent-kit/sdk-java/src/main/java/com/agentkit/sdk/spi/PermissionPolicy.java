package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.ToolSpec;
import com.fasterxml.jackson.databind.JsonNode;

/** 权限策略（RBAC：主体角色经 {@link CallContext#roles()} 携带）。经管线接通：fail-closed（实现抛异常=引擎按 deny）。 */
@Slot(name = "permission", mode = Slot.Mode.REPLACE, wired = true)
public interface PermissionPolicy {
    enum Verdict { ALLOW, ASK, DENY }

    record Decision(Verdict verdict, String reason) {}

    /** 引擎每次工具调用前询问。返回 allow/ask(reason)/deny(reason)。 */
    Decision check(CallContext ctx, String tool, String sideEffect, JsonNode arguments);
}
