package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.CallContext;
import com.fasterxml.jackson.databind.JsonNode;

/** 工具调用前后拦截（intercept，经管线接通：fail-open——实现抛异常=引擎跳过该 hook）。 */
@Slot(name = "hooks", mode = Slot.Mode.INTERCEPT, wired = true)
public interface Hook {
    /**
     * @param phase "before" 或 "after"
     * @return before 阶段返回非 null 字符串 = 拦截本次调用（返回值为原因）；其余返回 null 放行
     */
    String onTool(CallContext ctx, String phase, String tool, String callId,
                  JsonNode arguments, String resultPreview, boolean isError);
}
