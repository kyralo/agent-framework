package com.agentkit.sdk.protocol;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.node.ObjectNode;
import org.junit.jupiter.api.Test;

/** Envelope 的线上形状：字段名与 Rust 侧一一对应（snake_case），新字段向后兼容。 */
class EnvelopeTest {

    @Test
    void requestSerializesTraceIdAndDeadlineMs() throws Exception {
        ObjectNode payload = Json.MAPPER.createObjectNode().put("a", 1);
        Envelope env = new Envelope(1, "c7", Kind.REQUEST, "llm", "complete", "t-1", payload, null, 12345L);
        String wire = Json.MAPPER.writeValueAsString(env);
        assertTrue(wire.contains("\"trace_id\":\"t-1\""), wire);
        assertTrue(wire.contains("\"deadline_ms\":12345"), wire);

        Envelope back = Json.MAPPER.readValue(wire, Envelope.class);
        assertEquals(Kind.REQUEST, back.kind());
        assertEquals("c7", back.id());
        assertEquals("llm", back.slot());
        assertEquals("complete", back.method());
        assertEquals("t-1", back.traceId());
        assertEquals(12345L, back.deadlineMs());
        assertNull(back.error());
    }

    @Test
    void nullDeadlineIsOmittedForOldPeers() throws Exception {
        Envelope env = Envelope.response("r1", "", Json.MAPPER.createObjectNode());
        String wire = Json.MAPPER.writeValueAsString(env);
        assertTrue(!wire.contains("deadline_ms"), wire);
    }

    @Test
    void cancelFrameCarriesTheRequestId() {
        Envelope cancel = Envelope.cancel("c9");
        assertEquals(Kind.CANCEL, cancel.kind());
        assertEquals("c9", cancel.id());
    }

    @Test
    void eventFrameCarriesMethodAndId() {
        Envelope delta = Envelope.event("c9", "llm.delta", Json.MAPPER.createObjectNode().put("seq", 0));
        assertEquals(Kind.EVENT, delta.kind());
        assertEquals("c9", delta.id());
        assertEquals("llm.delta", delta.method());
    }

    @Test
    void kindWireValuesIncludeCancel() {
        assertEquals(Kind.CANCEL, Kind.fromWire("cancel"));
        assertEquals("cancel", Kind.CANCEL.wire());
        assertThrows(IllegalArgumentException.class, () -> Kind.fromWire("nope"));
    }

    @Test
    void failureRoundTrips() throws Exception {
        Envelope fail = Envelope.failure("r2", "t", "bad_request", "input is required");
        String wire = Json.MAPPER.writeValueAsString(fail);
        Envelope back = Json.MAPPER.readValue(wire, Envelope.class);
        assertEquals("bad_request", back.error().code());
        assertEquals("input is required", back.error().message());
    }
}
