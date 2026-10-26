package com.agentkit.sdk.model;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.util.concurrent.CancellationException;
import org.junit.jupiter.api.Test;

class CallContextTest {

    @Test
    void nullsBecomeEmptyStrings() {
        CallContext ctx = new CallContext(null, null, null);
        assertEquals("", ctx.traceId());
        assertEquals("", ctx.runId());
        assertEquals("", ctx.idempotencyKey());
    }

    @Test
    void cancellationFlagStartsFalseAndCanBeMarked() {
        CallContext ctx = new CallContext("t", "r", "r:c1");
        assertFalse(ctx.cancelled());
        ctx.markCancelled();
        assertTrue(ctx.cancelled());
    }

    @Test
    void checkCancelledThrowsAfterMarking() {
        CallContext ctx = new CallContext("t", "r", "r:c1");
        ctx.checkCancelled(); // 未取消时是空操作
        ctx.markCancelled();
        assertThrows(CancellationException.class, ctx::checkCancelled);
    }
}
