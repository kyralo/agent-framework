package com.agentkit.sdk.protocol;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;

import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import org.junit.jupiter.api.Test;

class FrameCodecTest {

    private static Envelope roundtrip(Envelope env) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        FrameCodec.write(out, env);
        return FrameCodec.read(new ByteArrayInputStream(out.toByteArray()));
    }

    @Test
    void roundTripKeepsAllFields() throws Exception {
        ObjectNode payload = Json.MAPPER.createObjectNode().put("text", "你好");
        Envelope env = new Envelope(1, "c1", Kind.REQUEST, "tools", "invoke", "t", payload, null, 99L);
        Envelope back = roundtrip(env);
        assertEquals(env, back);
    }

    @Test
    void cleanCloseAtFrameBoundaryIsNull() throws Exception {
        assertNull(FrameCodec.read(new ByteArrayInputStream(new byte[0])));
    }

    @Test
    void truncatedFrameIsAnError() throws Exception {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        FrameCodec.write(out, Envelope.response("c1", "", Json.MAPPER.createObjectNode()));
        byte[] bytes = out.toByteArray();
        byte[] truncated = new byte[bytes.length - 1];
        System.arraycopy(bytes, 0, truncated, 0, truncated.length);
        assertThrows(IOException.class, () -> FrameCodec.read(new ByteArrayInputStream(truncated)));
    }

    @Test
    void oversizedFrameIsRejected() {
        assertThrows(IOException.class, () -> {
            Envelope huge = Envelope.response("c1", "", Json.MAPPER.createObjectNode().put("pad", "x".repeat(17 * 1024 * 1024)));
            FrameCodec.write(new ByteArrayOutputStream(), huge);
        });
    }
}
