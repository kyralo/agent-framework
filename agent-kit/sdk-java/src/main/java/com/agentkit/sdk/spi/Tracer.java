package com.agentkit.sdk.spi;

import com.agentkit.sdk.model.CallContext;

/** 追踪接口。（追踪（replace，经管线接通；fail-open——实现抛异常仅记日志）。） */
@Slot(name = "tracer", mode = Slot.Mode.REPLACE, wired = true)
public interface Tracer {
    void span(CallContext ctx, String name, String detail);
}
