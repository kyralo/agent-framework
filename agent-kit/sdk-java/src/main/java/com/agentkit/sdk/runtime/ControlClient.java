package com.agentkit.sdk.runtime;

import com.agentkit.sdk.protocol.Envelope;
import com.agentkit.sdk.protocol.FrameCodec;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.protocol.Kind;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.atomic.AtomicLong;

/**
 * 控制连接：应用入口经它向基座下发任务。
 *
 * <p>与 Rust/TS 控制面一致：读线程按请求 id 分发响应，写端加锁——同一连接上可并发
 * {@code run()}，{@code cancel(runId)} 也能在 run 等待结果期间送达。这条连接断开，
 * 基座会认为入口已不在并退出。
 */
public final class ControlClient implements AutoCloseable {
    private final Socket socket;
    private final InputStream in;
    private final OutputStream out;
    private final AtomicLong seq = new AtomicLong(1);
    private final ConcurrentHashMap<String, CompletableFuture<Envelope>> pending = new ConcurrentHashMap<>();
    private Thread reader;

    private ControlClient(Socket socket) throws IOException {
        this.socket = socket;
        this.in = socket.getInputStream();
        this.out = socket.getOutputStream();
    }

    public static ControlClient connect(String host, int port, String token) throws IOException {
        return connect(host, port, token, false, false);
    }

    /** tls=true 时用语言原生 TLS 包裹（自签名证书可开 tlsInsecure）。 */
    public static ControlClient connect(String host, int port, String token, boolean tls, boolean tlsInsecure) throws IOException {
        Socket s;
        if (tls) {
            javax.net.ssl.SSLSocketFactory factory;
            if (tlsInsecure) {
                try {
                    javax.net.ssl.TrustManager trustAll = new javax.net.ssl.X509TrustManager() {
                        @Override public void checkClientTrusted(java.security.cert.X509Certificate[] c, String a) { }
                        @Override public void checkServerTrusted(java.security.cert.X509Certificate[] c, String a) { }
                        @Override public java.security.cert.X509Certificate[] getAcceptedIssuers() { return new java.security.cert.X509Certificate[0]; }
                    };
                    javax.net.ssl.SSLContext ctx = javax.net.ssl.SSLContext.getInstance("TLS");
                    ctx.init(null, new javax.net.ssl.TrustManager[] { trustAll }, new java.security.SecureRandom());
                    factory = ctx.getSocketFactory();
                } catch (java.security.GeneralSecurityException e) {
                    throw new IOException("cannot build trust-all TLS context: " + e.getMessage());
                }
            } else {
                factory = (javax.net.ssl.SSLSocketFactory) javax.net.ssl.SSLSocketFactory.getDefault();
            }
            s = factory.createSocket(host, port);
        } else {
            s = new Socket();
            s.connect(new InetSocketAddress(host, port), 3000);
        }
        s.setTcpNoDelay(true);
        ControlClient c = new ControlClient(s);

        ObjectNode hello = Json.MAPPER.createObjectNode();
        hello.put("protocol", Envelope.VERSION);
        hello.put("role", "control");
        hello.put("plugin", "entry");
        if (token != null) hello.put("token", token);
        FrameCodec.write(c.out, Envelope.hello("hello-control", hello));

        Envelope ack = FrameCodec.read(c.in);
        if (ack == null || ack.kind() != Kind.HELLO_ACK) {
            s.close();
            throw new IOException("control handshake failed: expected hello_ack");
        }
        if (ack.payload().hasNonNull("error")) {
            s.close();
            throw new IOException("base refused control connection: " + ack.payload().path("error").asText());
        }
        c.startReader();
        return c;
    }

    private void startReader() {
        reader = new Thread(this::readLoop, "agentkit-control");
        reader.setDaemon(true);
        reader.start();
    }

    /** 读线程：把 response 按请求 id 交给等待者；事件帧忽略（run 响应已带完整事件集）。 */
    private void readLoop() {
        try {
            Envelope env;
            while ((env = FrameCodec.read(in)) != null) {
                if (env.kind() != Kind.RESPONSE) {
                    continue;
                }
                CompletableFuture<Envelope> waiter = pending.remove(env.id());
                if (waiter != null) {
                    waiter.complete(env);
                }
            }
            failPending(new IOException("base closed the control connection"));
        } catch (IOException | RuntimeException e) {
            failPending(new IOException("control connection read failed: " + e.getMessage(), e));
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

    /** 健康检查：返回基座状态。 */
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

    /** 请求基座退出；基座可能已经退出，所以吞掉 IO 错误。 */
    public void shutdown() {
        try {
            call("shutdown", Json.MAPPER.createObjectNode());
        } catch (IOException ignored) {
            // 基座已退出
        }
    }

    private Envelope call(String method, ObjectNode payload) throws IOException {
        String id = "r" + seq.getAndIncrement();
        CompletableFuture<Envelope> waiter = new CompletableFuture<>();
        pending.put(id, waiter);
        try {
            synchronized (out) {
                FrameCodec.write(out, new Envelope(Envelope.VERSION, id, Kind.REQUEST, "agent", method, "", payload, null, null));
            }
        } catch (IOException e) {
            pending.remove(id);
            throw e;
        }
        Envelope resp;
        try {
            resp = waiter.get();
        } catch (InterruptedException e) {
            pending.remove(id);
            Thread.currentThread().interrupt();
            throw new IOException("interrupted while waiting for " + method, e);
        } catch (ExecutionException e) {
            Throwable cause = e.getCause();
            if (cause instanceof IOException io) {
                throw io;
            }
            throw new IOException(String.valueOf(cause), cause);
        }
        if (resp.error() != null) {
            throw new AgentException(resp.error().code(), resp.error().message());
        }
        return resp;
    }

    @Override
    public void close() {
        try {
            socket.close();
        } catch (IOException ignored) {
            // 关闭时的错误无需处理
        }
        failPending(new IOException("control connection closed"));
    }
}
