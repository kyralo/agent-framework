package com.agentkit.sdk.runtime;

import com.agentkit.sdk.protocol.Envelope;
import com.agentkit.sdk.protocol.FrameCodec;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.protocol.Kind;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.atomic.AtomicLong;

/**
 * 控制连接：应用入口经它向基座下发任务。
 *
 * <p>与 Rust/TS 控制面一致：读线程按请求 id 分发响应，写端加锁——同一连接上可并发
 * {@code run()}，{@code cancel(runId)} 也能在 run 等待结果期间送达。
 *
 * <p>断线恢复：hello 带稳定 {@code session_id}；连接失败后按指数退避重连，并用
 * <b>原请求 id + 原 payload</b> 重放。基座按请求幂等表返回原结果（运行中则等待），
 * 不会重复启动 run。旧基座不具备该能力时，重连后仍可能失败，由调用方看到原始异常。
 */
public final class ControlClient implements AutoCloseable {
    private final String host;
    private final int port;
    private final String token;
    private final boolean tls;
    private final boolean tlsInsecure;
    private final String sessionId;

    private volatile Socket socket;
    private volatile InputStream in;
    private volatile OutputStream out;
    private volatile long generation = 0;
    private volatile boolean closing = false;
    private volatile JsonNode serverInfo;
    private volatile boolean resumable;

    private final Object connLock = new Object();
    private volatile javax.net.ssl.SSLSocketFactory cachedSslFactory;
    private final AtomicLong seq = new AtomicLong(1);
    private final ConcurrentHashMap<String, CompletableFuture<Envelope>> pending = new ConcurrentHashMap<>();

    private ControlClient(String host, int port, String token, boolean tls, boolean tlsInsecure, String sessionId) {
        this.host = host;
        this.port = port;
        this.token = token;
        this.tls = tls;
        this.tlsInsecure = tlsInsecure;
        this.sessionId = sessionId;
    }

    public static ControlClient connect(String host, int port, String token) throws IOException {
        return connect(host, port, token, false, false);
    }

    /** tls=true 时用语言原生 TLS 包裹（自签名证书可开 tlsInsecure）。 */
    public static ControlClient connect(String host, int port, String token, boolean tls, boolean tlsInsecure) throws IOException {
        String sessionId = "s-" + UUID.randomUUID().toString().replace("-", "");
        ControlClient c = new ControlClient(host, port, token, tls, tlsInsecure, sessionId);
        c.open();
        return c;
    }

    private javax.net.ssl.SSLSocketFactory sslSocketFactory() throws IOException {
        javax.net.ssl.SSLSocketFactory f = cachedSslFactory;
        if (f != null) return f;
        if (tlsInsecure) {
            try {
                javax.net.ssl.TrustManager trustAll = new javax.net.ssl.X509TrustManager() {
                    @Override public void checkClientTrusted(java.security.cert.X509Certificate[] c, String a) { }
                    @Override public void checkServerTrusted(java.security.cert.X509Certificate[] c, String a) { }
                    @Override public java.security.cert.X509Certificate[] getAcceptedIssuers() { return new java.security.cert.X509Certificate[0]; }
                };
                javax.net.ssl.SSLContext ctx = javax.net.ssl.SSLContext.getInstance("TLS");
                ctx.init(null, new javax.net.ssl.TrustManager[] { trustAll }, new java.security.SecureRandom());
                f = ctx.getSocketFactory();
            } catch (java.security.GeneralSecurityException e) {
                throw new IOException("cannot build trust-all TLS context: " + e.getMessage());
            }
        } else {
            f = (javax.net.ssl.SSLSocketFactory) javax.net.ssl.SSLSocketFactory.getDefault();
        }
        cachedSslFactory = f;
        return f;
    }

    private Socket createSocket() throws IOException {
        // 先以 3000ms 超时建立底层 TCP 连接再包裹 TLS，保证 TLS 重连也有连接超时并复用 SSLSocketFactory。
        Socket raw = new Socket();
        raw.connect(new InetSocketAddress(host, port), 3000);
        raw.setTcpNoDelay(true);
        if (tls) {
            Socket tlsSock = sslSocketFactory().createSocket(raw, host, port, true);
            tlsSock.setTcpNoDelay(true);
            return tlsSock;
        }
        return raw;
    }

    /** 建立一条新连接并完成 control 握手。调用方持有 connLock。 */
    private void open() throws IOException {
        synchronized (connLock) {
            Socket s = createSocket();
            try {
                // 握手短超时：重连到“还在 listen 但已无人 accept”的端口时不能永久阻塞。
                s.setSoTimeout(5000);
                InputStream sin = new BufferedInputStream(s.getInputStream(), 64 * 1024);
                OutputStream sout = new BufferedOutputStream(s.getOutputStream(), 64 * 1024);
                ObjectNode hello = Json.MAPPER.createObjectNode();
                hello.put("protocol", Envelope.VERSION);
                hello.put("role", "control");
                hello.put("plugin", "entry");
                hello.put("session_id", sessionId);
                if (token != null) hello.put("token", token);
                FrameCodec.write(sout, Envelope.hello("hello-control", hello));

                Envelope ack = FrameCodec.read(sin);
                if (ack == null) {
                    throw new IOException("control handshake failed: connection closed");
                }
                if (ack.kind() != Kind.HELLO_ACK) {
                    throw new ControlHandshakeException("control handshake failed: expected hello_ack");
                }
                JsonNode payload = ack.payload();
                if (payload != null && payload.hasNonNull("error")) {
                    throw new ControlHandshakeException("base refused control connection: " + payload.path("error").asText());
                }
                if (closing) {
                    throw new IOException("control connection closed");
                }
                if (payload != null && payload.hasNonNull("server")) {
                    serverInfo = payload.get("server");
                }
                resumable = payload != null && payload.path("resumable").asBoolean(false);
                s.setSoTimeout(0); // 长连接：等待响应/事件不设 socket 级超时

                Socket old = socket;
                socket = s;
                in = sin;
                out = sout;
                generation++;
                long gen = generation;
                if (old != null) closeQuietly(old);
                startReader(s, sin, gen);
            } catch (IOException | RuntimeException e) {
                closeQuietly(s);
                throw e;
            }
        }
    }

    private void startReader(Socket s, InputStream sin, long gen) {
        Thread reader = new Thread(() -> {
            try {
                Envelope env;
                while ((env = FrameCodec.read(sin)) != null) {
                    if (env.kind() != Kind.RESPONSE) {
                        continue; // 事件帧：run 响应 payload 里已带完整事件集
                    }
                    CompletableFuture<Envelope> waiter = pending.remove(env.id());
                    if (waiter != null) {
                        waiter.complete(env);
                    }
                }
                failPendingIfCurrent(gen, new IOException("base closed the control connection"));
            } catch (IOException | RuntimeException e) {
                failPendingIfCurrent(gen, new IOException("control connection read failed: " + e.getMessage(), e));
            } finally {
                synchronized (connLock) {
                    if (socket == s) {
                        socket = null;
                    }
                }
                closeQuietly(s);
            }
        }, "agentkit-control");
        reader.setDaemon(true);
        reader.start();
    }

    private void failPendingIfCurrent(long gen, IOException error) {
        synchronized (connLock) {
            if (gen != generation) {
                return; // 旧连接的读线程晚于新连接失败：不能清掉新连接上的等待者
            }
            failPending(error);
        }
    }

    private void failPending(IOException error) {
        for (String id : pending.keySet()) {
            CompletableFuture<Envelope> waiter = pending.remove(id);
            if (waiter != null) {
                waiter.completeExceptionally(error);
            }
        }
    }

    private long ensureConnected(long failedGeneration) throws IOException {
        synchronized (connLock) {
            if (closing) {
                throw new IOException("control connection closed");
            }
            if (socket != null && !socket.isClosed() && generation != failedGeneration) {
                return generation;
            }
            open();
            return generation;
        }
    }

    private void reconnectQuietly(long failedGeneration) {
        try {
            ensureConnected(failedGeneration);
        } catch (IOException ignored) {
            // 下一轮循环会再试
        }
    }

    private static void sleepBackoff(int attempt) throws IOException {
        try {
            Thread.sleep(Math.min(100L << Math.min(attempt, 6), 5000L));
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new IOException("interrupted while reconnecting control connection", e);
        }
    }

    public RunResult run(String input, RunOptions options) throws IOException {
        ObjectNode payload = Json.MAPPER.createObjectNode().put("input", input);
        if (options.profile() != null) payload.put("profile", options.profile());
        if (options.sessionId() != null) payload.put("session_id", options.sessionId());
        if (options.roles() != null && !options.roles().isEmpty()) {
            com.fasterxml.jackson.databind.node.ArrayNode arr = payload.putArray("roles");
            options.roles().forEach(arr::add);
        }
        if (options.continueSession()) payload.put("continue_session", true);
        return Json.MAPPER.treeToValue(call("run", payload).payload(), RunResult.class);
    }

    /** 批准或拒绝一个挂起的运行，并让它继续。令牌只能用一次。 */
    public RunResult resume(String resumeToken, boolean approve) throws IOException {
        ObjectNode payload = Json.MAPPER.createObjectNode().put("resume_token", resumeToken).put("approve", approve);
        return Json.MAPPER.treeToValue(call("resume", payload).payload(), RunResult.class);
    }

    /** 写会话草稿区。每个命名空间序列化后不超过 64 KiB，每个会话最多 32 个命名空间。 */
    public void scratchPut(String sessionId, String namespace, JsonNode value) throws IOException {
        ObjectNode payload = Json.MAPPER.createObjectNode().put("session_id", sessionId).put("namespace", namespace);
        payload.set("value", value);
        call("scratch_put", payload);
    }

    /** 读会话草稿区；不存在返回 null。 */
    public JsonNode scratchGet(String sessionId, String namespace) throws IOException {
        ObjectNode payload = Json.MAPPER.createObjectNode().put("session_id", sessionId).put("namespace", namespace);
        JsonNode v = call("scratch_get", payload).payload().path("value");
        return v.isNull() || v.isMissingNode() ? null : v;
    }

    /** 列举基座内全部活跃运行（running/suspended）。 */
    public JsonNode listRuns() throws IOException {
        return call("list_runs", Json.MAPPER.createObjectNode()).payload();
    }

    /** 取消一个活跃运行（协作式：下一步边界生效）。 */
    public boolean cancel(String runId) throws IOException {
        var payload = Json.MAPPER.createObjectNode().put("run_id", runId);
        return call("cancel", payload).payload().path("cancelled").asBoolean(false);
    }

    public JsonNode status() throws IOException {
        return call("status", Json.MAPPER.createObjectNode()).payload();
    }

    /** hello_ack 的 server 块（version/protocol/features）；旧基座为空。 */
    public JsonNode serverInfo() {
        return serverInfo;
    }

    public boolean resumable() {
        return resumable;
    }

    public String sessionId() {
        return sessionId;
    }

    /** 请求基座退出；基座可能已经退出，所以吞掉 IO 错误。 */
    public void shutdown() {
        try {
            callWithId("r" + seq.getAndIncrement(), "shutdown", Json.MAPPER.createObjectNode(), 1);
        } catch (IOException ignored) {
            // 基座已退出
        }
    }

    private Envelope call(String method, ObjectNode payload) throws IOException {
        return callWithId("r" + seq.getAndIncrement(), method, payload, 10);
    }

    private Envelope callWithId(String id, String method, ObjectNode payload, int attempts) throws IOException {
        IOException last = null;
        for (int attempt = 0; attempt < attempts; attempt++) {
            if (closing) {
                throw new IOException("control connection closed");
            }
            long gen;
            try {
                gen = ensureConnected(-1L);
            } catch (ControlHandshakeException e) {
                throw e;
            } catch (IOException e) {
                last = e;
                if (attempt + 1 >= attempts || !resumable) break;
                sleepBackoff(attempt);
                continue;
            }
            CompletableFuture<Envelope> waiter = new CompletableFuture<>();
            pending.put(id, waiter);
            try {
                OutputStream o = out;
                if (o == null) throw new IOException("control connection closed");
                synchronized (o) {
                    FrameCodec.write(o, new Envelope(Envelope.VERSION, id, Kind.REQUEST, "agent", method, "", payload, null, null, null));
                }
            } catch (IOException e) {
                pending.remove(id);
                last = e;
                if (attempt + 1 >= attempts || !resumable) break;
                reconnectQuietly(gen);
                sleepBackoff(attempt);
                continue;
            }
            try {
                Envelope resp = waiter.get();
                if (resp.error() != null) {
                    throw new AgentException(resp.error().code(), resp.error().message());
                }
                return resp;
            } catch (InterruptedException e) {
                pending.remove(id);
                Thread.currentThread().interrupt();
                throw new IOException("interrupted while waiting for " + method, e);
            } catch (ExecutionException e) {
                Throwable cause = e.getCause();
                if (cause instanceof IOException io) {
                    last = io;
                    if (attempt + 1 >= attempts || !resumable) break;
                    reconnectQuietly(gen);
                    sleepBackoff(attempt);
                    continue;
                }
                throw new IOException(String.valueOf(cause), cause);
            }
        }
        throw new IOException("control call failed after retries: " + last, last);
    }

    private static void closeQuietly(Socket s) {
        if (s == null) return;
        try {
            s.close();
        } catch (IOException ignored) {
            // 关闭时的错误无需处理
        }
    }

    @Override
    public void close() {
        closing = true;
        Socket s;
        synchronized (connLock) {
            s = socket;
            socket = null;
            in = null;
            out = null;
        }
        closeQuietly(s);
        failPending(new IOException("control connection closed"));
    }

    /** 握手被基座拒绝：不重试（坏令牌/协议不匹配重试也不会成功）。 */
    private static final class ControlHandshakeException extends IOException {
        ControlHandshakeException(String message) {
            super(message);
        }
    }
}
