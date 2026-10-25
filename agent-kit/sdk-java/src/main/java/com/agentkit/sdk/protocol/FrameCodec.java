package com.agentkit.sdk.protocol;

import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;

/** 长度前缀帧：4 字节大端长度 + UTF-8 JSON。 */
public final class FrameCodec {
    public static final int MAX_FRAME = 16 * 1024 * 1024;

    private FrameCodec() {}

    public static void write(OutputStream out, Envelope env) throws IOException {
        byte[] body = Json.MAPPER.writeValueAsBytes(env);
        if (body.length > MAX_FRAME) throw new IOException("frame too large: " + body.length);
        out.write(ByteBuffer.allocate(4).putInt(body.length).array());
        out.write(body);
        out.flush();
    }

    /** 读一帧；对端在帧边界干净关闭时返回 null。 */
    public static Envelope read(InputStream in) throws IOException {
        int first = in.read();
        if (first < 0) return null;
        byte[] len = new byte[4];
        len[0] = (byte) first;
        readFully(in, len, 1, 3);
        int n = ByteBuffer.wrap(len).getInt();
        if (n < 0 || n > MAX_FRAME) throw new IOException("bad frame length: " + n);
        byte[] body = new byte[n];
        readFully(in, body, 0, n);
        return Json.MAPPER.readValue(new String(body, StandardCharsets.UTF_8), Envelope.class);
    }

    private static void readFully(InputStream in, byte[] buf, int off, int len) throws IOException {
        int done = 0;
        while (done < len) {
            int r = in.read(buf, off + done, len - done);
            if (r < 0) throw new EOFException("connection closed mid-frame");
            done += r;
        }
    }
}
