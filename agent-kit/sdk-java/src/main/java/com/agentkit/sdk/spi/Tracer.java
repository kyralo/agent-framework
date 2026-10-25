package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.CallContext;

/** 追踪接口。（契约已定义，管线尚未接通） */
@Slot(name = "tracer", mode = Slot.Mode.REPLACE)
public interface Tracer {
    void span(CallContext ctx, String name, String detail);
}
