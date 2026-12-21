package com.agentkit.sdk.protocol;

import java.io.EOFException;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;

/** 长度前缀帧：4 字节大端长度 + UTF-8 JSON。 */
public final class FrameCodec {
    public static final int MAX_FRAME = 16 * 1024 * 1024;

    private FrameCodec() {}

    public static void write(OutputStream out, Envelope env) throws IOException {
        byte[] body = Json.MAPPER.writeValueAsBytes(env);
        if (body.length > MAX_FRAME) throw new IOException("frame too large: " + body.length);
        // 单缓冲合并 [4B 长度头 | JSON 体] 一次写出，避免 TCP_NODELAY 拆包。
        byte[] frame = new byte[4 + body.length];
        int len = body.length;
        frame[0] = (byte) (len >>> 24);
        frame[1] = (byte) (len >>> 16);
        frame[2] = (byte) (len >>> 8);
        frame[3] = (byte) len;
        System.arraycopy(body, 0, frame, 4, len);
        out.write(frame);
        out.flush();
    }

    /** 读一帧；对端在帧边界干净关闭时返回 null。 */
    public static Envelope read(InputStream in) throws IOException {
        int first = in.read();
        if (first < 0) return null;
        byte[] len = new byte[4];
        len[0] = (byte) first;
        readFully(in, len, 1, 3);
        int n = ((len[0] & 0xFF) << 24)
                | ((len[1] & 0xFF) << 16)
                | ((len[2] & 0xFF) << 8)
                | (len[3] & 0xFF);
        if (n < 0 || n > MAX_FRAME) throw new IOException("bad frame length: " + n);
        byte[] body = new byte[n];
        readFully(in, body, 0, n);
        // 直接从 UTF-8 字节数组反序列化，省去额外 String 拷贝。
        return Json.MAPPER.readValue(body, Envelope.class);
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
