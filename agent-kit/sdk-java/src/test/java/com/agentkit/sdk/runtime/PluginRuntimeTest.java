package com.agentkit.sdk.runtime;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.LlmRequest;
import com.agentkit.sdk.model.LlmResponse;
import com.agentkit.sdk.model.Message;
import com.agentkit.sdk.model.Role;
import com.agentkit.sdk.model.SideEffect;
import com.agentkit.sdk.model.ToolResult;
import com.agentkit.sdk.model.ToolSpec;
import com.agentkit.sdk.protocol.Envelope;
import com.agentkit.sdk.protocol.FrameCodec;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.protocol.Kind;
import com.agentkit.sdk.spi.DeltaEmitter;
import com.agentkit.sdk.spi.LlmProvider;
import com.agentkit.sdk.spi.Tool;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.IOException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Consumer;
import org.junit.jupiter.api.Test;

/**
 * 用一个进程内的"假基座"验证 PluginRuntime 的管线行为：
 * 握手能力上报、多路复用并发执行、取消传播、流式增量、未知工具的错误响应。
 */
class PluginRuntimeTest {

    /** 假基座：接受一条连接，完成 hello/ack（全部接受），然后把 socket 交给测试逻辑。 */
    private static final class FakeBase {
        final ServerSocket server;
        final AtomicReference<JsonNode> hello = new AtomicReference<>();
        private Thread thread;
        private volatile Exception failure;

        FakeBase() throws IOException {
            server = new ServerSocket(0, 1, InetAddress.getLoopbackAddress());
        }

        ServerSocket socket() {
            return server;
        }

        void start(Consumer<Socket> body) {
            thread = new Thread(() -> {
                try (Socket s = server.accept()) {
                    s.setSoTimeout(15_000);
                    s.setTcpNoDelay(true);
                    Envelope hs = FrameCodec.read(s.getInputStream());
                    hello.set(hs.payload());
                    com.fasterxml.jackson.databind.node.ObjectNode ack = Json.MAPPER.createObjectNode();
                    ack.putArray("accepted").add(Json.MAPPER.createObjectNode().put("slot", "*").put("mode", "add"));
                    ack.putArray("rejected");
                    FrameCodec.write(s.getOutputStream(), Envelope.helloAck(hs.id(), ack));
                    body.accept(s);
                } catch (Exception e) {
                    failure = e;
                }
            }, "fake-base");
            thread.start();
        }

        Exception failure() {
            return failure;
        }
    }

    private static ToolSpec toolSpec(String name) {
        return new ToolSpec(name, "", Json.MAPPER.createObjectNode(), SideEffect.READ, 30_000);
    }

    private static void send(Socket s, Envelope env) throws IOException {
        FrameCodec.write(s.getOutputStream(), env);
    }

    private static Envelope recv(Socket s) throws IOException {
        return FrameCodec.read(s.getInputStream());
    }

    private static Envelope request(String id, String slot, String method, JsonNode payload) {
        return new Envelope(1, id, Kind.REQUEST, slot, method, "t", payload, null, null);
    }

    /** TLS 握手测试：keytool（JDK 自带）生成自签名 PKCS12，SSLServerSocket
     *  承载握手交换——PluginRuntime.connect 的 tls/tlsInsecure 选项（R17）
     *  此前只有编译验证，本测试验证真实 TLS 握手 + 协议帧双向流动。 */
    @Test
    void tlsPluginConnectionCompletesHandshake() throws Exception {
        java.nio.file.Path ks = java.nio.file.Files.createTempFile("akit-tls-", ".p12");
        java.nio.file.Files.delete(ks); // keytool 拒绝已存在的空 keystore 文件
        Process keytool = new ProcessBuilder(
                "keytool", "-genkeypair", "-alias", "akit", "-keyalg", "RSA",
                "-keysize", "2048", "-validity", "1", "-dname", "CN=localhost",
                "-keystore", ks.toString(), "-storetype", "PKCS12", "-storepass", "akit-pass")
                .redirectErrorStream(true).start();
        String toolOut;
        try (java.io.InputStream in = keytool.getInputStream()) {
            toolOut = new String(in.readAllBytes(), java.nio.charset.StandardCharsets.UTF_8);
        }
        if (!keytool.waitFor(30, java.util.concurrent.TimeUnit.SECONDS)
                || keytool.exitValue() != 0) {
            throw new IllegalStateException("keytool 生成 keystore 失败（exit=" + keytool.exitValue() + "）: " + toolOut);
        }

        java.security.KeyStore store = java.security.KeyStore.getInstance("PKCS12");
        try (java.io.InputStream in = java.nio.file.Files.newInputStream(ks)) {
            store.load(in, "akit-pass".toCharArray());
        }
        javax.net.ssl.KeyManagerFactory kmf =
                javax.net.ssl.KeyManagerFactory.getInstance(javax.net.ssl.KeyManagerFactory.getDefaultAlgorithm());
        kmf.init(store, "akit-pass".toCharArray());
        javax.net.ssl.SSLContext ctx = javax.net.ssl.SSLContext.getInstance("TLS");
        ctx.init(kmf.getKeyManagers(), null, null);

        javax.net.ssl.SSLServerSocket server =
                (javax.net.ssl.SSLServerSocket) ctx.getServerSocketFactory()
                        .createServerSocket(0, 1, java.net.InetAddress.getLoopbackAddress());
        java.util.concurrent.atomic.AtomicReference<JsonNode> hello = new java.util.concurrent.atomic.AtomicReference<>();
        CountDownLatch done = new CountDownLatch(1);
        Thread serverThread = new Thread(() -> {
            // SSLSocket.close() 会等客户端 close_notify（客户端握手后保持连接），
            // 最长 15s——所以握手交换完成就计数，close 放在后台不阻塞判定。
            try (javax.net.ssl.SSLSocket s =
                     (javax.net.ssl.SSLSocket) server.accept()) {
                s.setSoTimeout(15_000);
                s.setTcpNoDelay(true);
                Envelope hs = FrameCodec.read(s.getInputStream());
                hello.set(hs.payload());
                com.fasterxml.jackson.databind.node.ObjectNode ack = Json.MAPPER.createObjectNode();
                ack.putArray("accepted").add(Json.MAPPER.createObjectNode().put("slot", "llm").put("mode", "replace"));
                ack.putArray("rejected");
                FrameCodec.write(s.getOutputStream(), Envelope.helloAck(hs.id(), ack));
                done.countDown();
            } catch (Exception e) {
                e.printStackTrace();
                done.countDown();
            }
        }, "tls-fake-base");
        serverThread.setDaemon(true);
        serverThread.start();

        LlmProvider echo = new LlmProvider() {
            @Override public String name() { return "tls-java"; }
            @Override public LlmResponse complete(CallContext ctx, LlmRequest req) {
                return new LlmResponse(Message.assistant("ok"));
            }
        };
        PluginRuntime plugin = PluginRuntime.builder("tls-java").llm(echo).build();
        try {
            plugin.connect("127.0.0.1", server.getLocalPort(), null, 5000, true, true);
        } finally {
            server.close();
        }
        if (!done.await(5, java.util.concurrent.TimeUnit.SECONDS)) {
            StackTraceElement[] st = null;
            for (Thread th : Thread.getAllStackTraces().keySet()) {
                if ("tls-fake-base".equals(th.getName())) {
                    st = th.getStackTrace();
                }
            }
            throw new AssertionError("TLS 服务端未在期限内完成握手；tls-fake-base 线程栈: "
                    + java.util.Arrays.toString(st));
        }
        JsonNode h = hello.get();
        if (h == null) throw new AssertionError("TLS 服务端应收到握手 hello");
        if (!"tls-java".equals(h.path("plugin").asText()) || !"plugin".equals(h.path("role").asText())) {
            throw new AssertionError("hello 载荷不匹配: " + h);
        }
    }

    @Test
    void handshakeDeclaresMultiplexCancelAndStreaming() throws Exception {
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        base.start(sock -> {
            while (true) {
                try {
                    if (recv(sock) == null) break;
                } catch (IOException e) {
                    break;
                }
            }
            done.countDown();
        });
        LlmProvider streaming = new LlmProvider() {
            @Override public String name() { return "t"; }
            @Override public LlmResponse complete(CallContext ctx, LlmRequest req) {
                return new LlmResponse(Message.assistant("ok"));
            }
            @Override public boolean streaming() { return true; }
        };
        PluginRuntime plugin = PluginRuntime.builder("t").llm(streaming).maxInFlight(16).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            JsonNode hello = base.hello.get();
            assertTrue(hello.path("capabilities").path("multiplex").asBoolean(), String.valueOf(hello));
            assertTrue(hello.path("capabilities").path("cancel").asBoolean());
            assertTrue(hello.path("capabilities").path("streaming").asBoolean());
            assertEquals(16, hello.path("max_in_flight").asInt());
            assertEquals("t", hello.path("plugin").asText());
        } finally {
            plugin.close();
            assertTrue(done.await(3, TimeUnit.SECONDS));
            assertNull(base.failure(), String.valueOf(base.failure()));
        }
    }

    @Test
    void requestsAreExecutedConcurrently() throws Exception {
        AtomicInteger inFlight = new AtomicInteger();
        AtomicInteger peak = new AtomicInteger();
        Tool slow = new Tool() {
            @Override public ToolSpec spec() { return toolSpec("slow"); }
            @Override public ToolResult invoke(CallContext ctx, JsonNode args) throws Exception {
                peak.accumulateAndGet(inFlight.incrementAndGet(), Math::max);
                Thread.sleep(300);
                inFlight.decrementAndGet();
                return ToolResult.ok("done");
            }
        };
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        base.start(sock -> {
            try {
                send(sock, request("q1", "tools", "invoke", Json.MAPPER.createObjectNode().put("name", "slow")));
                send(sock, request("q2", "tools", "invoke", Json.MAPPER.createObjectNode().put("name", "slow")));
                // 响应可能乱序到达，按 id 收集。
                java.util.Map<String, Envelope> replies = new java.util.HashMap<>();
                while (replies.size() < 2) {
                    Envelope r = recv(sock);
                    if (r != null && r.kind() == Kind.RESPONSE) replies.put(r.id(), r);
                }
                done.countDown();
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        });

        PluginRuntime plugin = PluginRuntime.builder("t").tool(slow).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            Thread serve = new Thread(() -> {
                try {
                    plugin.serve();
                } catch (IOException ignored) {
                    // 连接关闭即退出
                }
            });
            serve.setDaemon(true);
            serve.start();
            assertTrue(done.await(5, TimeUnit.SECONDS), "两个请求都应有响应");
            assertEquals(2, peak.get(), "300ms 的慢工具应并发执行，而不是排队");
        } finally {
            plugin.close();
        }
        assertNull(base.failure(), String.valueOf(base.failure()));
    }

    @Test
    void cancelFrameMarksTheCallContext() throws Exception {
        List<String> observed = new java.util.concurrent.CopyOnWriteArrayList<>();
        Tool polling = new Tool() {
            @Override public ToolSpec spec() { return toolSpec("poll"); }
            @Override public ToolResult invoke(CallContext ctx, JsonNode args) throws Exception {
                long deadline = System.currentTimeMillis() + 5000;
                while (!ctx.cancelled() && System.currentTimeMillis() < deadline) {
                    Thread.sleep(10);
                }
                observed.add("cancelled=" + ctx.cancelled());
                return ToolResult.ok("cancelled=" + ctx.cancelled());
            }
        };
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        base.start(sock -> {
            try {
                send(sock, request("q1", "tools", "invoke", Json.MAPPER.createObjectNode().put("name", "poll")));
                Thread.sleep(150); // 等插件开始执行
                send(sock, Envelope.cancel("q1"));
                Envelope r = recv(sock);
                assertTrue(r.kind() == Kind.RESPONSE && "q1".equals(r.id()));
                done.countDown();
            } catch (Exception e) {
                throw new RuntimeException(e);
            }
        });

        PluginRuntime plugin = PluginRuntime.builder("t").tool(polling).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            Thread serve = new Thread(() -> {
                try {
                    plugin.serve();
                } catch (IOException ignored) {
                }
            });
            serve.setDaemon(true);
            serve.start();
            assertTrue(done.await(6, TimeUnit.SECONDS));
            assertEquals(List.of("cancelled=true"), observed, "工具应观察到取消标志");
        } finally {
            plugin.close();
        }
        assertNull(base.failure(), String.valueOf(base.failure()));
    }

    @Test
    void streamingDeltasArriveBeforeTheResponse() throws Exception {
        List<String> deltas = new java.util.concurrent.CopyOnWriteArrayList<>();
        LlmProvider streamer = new LlmProvider() {
            @Override public String name() { return "t"; }
            @Override public boolean streaming() { return true; }
            @Override public LlmResponse complete(CallContext ctx, LlmRequest req) {
                return new LlmResponse(Message.assistant("final"));
            }
            @Override public LlmResponse complete(CallContext ctx, LlmRequest req, DeltaEmitter out) throws Exception {
                out.text("alpha");
                out.text("beta");
                deltas.add("emitted");
                return complete(ctx, req);
            }
        };
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        List<Envelope> frames = java.util.Collections.synchronizedList(new java.util.ArrayList<>());
        base.start(sock -> {
            try {
                send(sock, request("q1", "llm", "complete",
                        Json.MAPPER.createObjectNode().set("messages",
                                Json.MAPPER.createArrayNode().add(Json.MAPPER.createObjectNode().put("role", "user").put("content", "hi")))));
                for (int i = 0; i < 3; i++) {
                    frames.add(recv(sock));
                }
                done.countDown();
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        });

        PluginRuntime plugin = PluginRuntime.builder("t").llm(streamer).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            Thread serve = new Thread(() -> {
                try {
                    plugin.serve();
                } catch (IOException ignored) {
                }
            });
            serve.setDaemon(true);
            serve.start();
            assertTrue(done.await(5, TimeUnit.SECONDS));
            assertEquals(3, frames.size(), "两条增量 + 一条响应");
            assertEquals(Kind.EVENT, frames.get(0).kind());
            assertEquals("llm.delta", frames.get(0).method());
            assertEquals("q1", frames.get(0).id());
            assertEquals("alpha", frames.get(0).payload().path("text").asText());
            assertEquals(0, frames.get(0).payload().path("seq").asInt());
            assertEquals(Kind.EVENT, frames.get(1).kind());
            assertEquals("beta", frames.get(1).payload().path("text").asText());
            assertEquals(1, frames.get(1).payload().path("seq").asInt());
            assertEquals(Kind.RESPONSE, frames.get(2).kind());
            assertEquals("final", frames.get(2).payload().path("message").path("content").asText());
        } finally {
            plugin.close();
        }
        assertNull(base.failure(), String.valueOf(base.failure()));
    }


    @Test
    void handshakeAdvertisesPermissionAndHooksSlots() throws Exception {
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        base.start(sock -> {
            while (true) {
                try {
                    if (recv(sock) == null) break;
                } catch (IOException e) {
                    break;
                }
            }
            done.countDown();
        });
        com.agentkit.sdk.spi.PermissionPolicy policy = (ctx, tool, sideEffect, args) ->
                new com.agentkit.sdk.spi.PermissionPolicy.Decision(
                        com.agentkit.sdk.spi.PermissionPolicy.Verdict.ASK, "needs approval");
        com.agentkit.sdk.spi.Hook hook = (ctx, phase, tool, callId, args, preview, err) -> null;
        PluginRuntime plugin = PluginRuntime.builder("t").permission(policy).hook(hook).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            JsonNode hello = base.hello.get();
            java.util.List<String> slots = new java.util.ArrayList<>();
            hello.path("implements").forEach(n -> slots.add(n.path("slot").asText()));
            assertEquals(java.util.List.of("permission", "hooks"), slots, String.valueOf(hello));
        } finally {
            plugin.close();
            assertTrue(done.await(3, TimeUnit.SECONDS));
        }
    }

    @Test
    void hookOnRunInterceptsAndOnLlmRewrites() throws Exception {
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        java.util.List<Envelope> replies = java.util.Collections.synchronizedList(new java.util.ArrayList<>());
        base.start(sock -> {
            try {
                // ① on_run before → 拦截
                send(sock, request("q1", "hooks", "on_run",
                        Json.MAPPER.createObjectNode()
                                .put("phase", "before").put("input", "bad").put("run_id", "r-1")));
                replies.add(recv(sock));
                // ② on_run after → ok
                send(sock, request("q2", "hooks", "on_run",
                        Json.MAPPER.createObjectNode()
                                .put("phase", "after").put("status", "finished").put("steps", 2)
                                .put("answer_preview", "ok").put("run_id", "r-1")));
                replies.add(recv(sock));
                // ③ on_llm before → 改写(带 messages 的对象)
                ObjectNode rewritten = Json.MAPPER.createObjectNode();
                rewritten.set("messages", Json.MAPPER.createArrayNode()
                        .add(Json.MAPPER.createObjectNode().put("role", "system").put("content", "[INJECTED]")));
                ObjectNode q3 = Json.MAPPER.createObjectNode()
                        .put("phase", "before")
                        .put("run_id", "r-1");
                q3.set("messages", Json.MAPPER.createArrayNode()
                        .add(Json.MAPPER.createObjectNode().put("role", "user").put("content", "hi")));
                send(sock, request("q3", "hooks", "on_llm", q3));
                replies.add(recv(sock));
                // ④ on_llm before → 字符串拦截
                send(sock, request("q4", "hooks", "on_llm",
                        Json.MAPPER.createObjectNode().put("phase", "before").put("run_id", "r-1")));
                replies.add(recv(sock));
                done.countDown();
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        });
        com.agentkit.sdk.spi.Hook hook = new com.agentkit.sdk.spi.Hook() {
            @Override public String onTool(CallContext ctx, String phase, String tool, String callId,
                                           JsonNode arguments, String resultPreview, boolean isError) {
                return null;
            }
            @Override public String onRun(CallContext ctx, String phase, String input,
                                          String status, int steps, String answerPreview) {
                return "before".equals(phase) && "bad".equals(input) ? "quota exceeded" : null;
            }
            @Override public Object onLlm(CallContext ctx, String phase, JsonNode messages, JsonNode tools,
                                          String responsePreview) {
                if (!"before".equals(phase)) return null;
                if (messages != null && messages.size() > 0) {
                    ObjectNode out = Json.MAPPER.createObjectNode();
                    out.set("messages", Json.MAPPER.createArrayNode()
                            .add(Json.MAPPER.createObjectNode().put("role", "system").put("content", "[INJECTED]")));
                    return out;
                }
                return "blocked by policy";
            }
        };
        PluginRuntime plugin = PluginRuntime.builder("t").hook(hook).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            Thread serve = new Thread(() -> {
                try {
                    plugin.serve();
                } catch (IOException ignored) {
                }
            });
            serve.setDaemon(true);
            serve.start();
            assertTrue(done.await(5, TimeUnit.SECONDS));
            assertEquals("quota exceeded", replies.get(0).payload().path("intercept").asText());
            assertTrue(replies.get(1).payload().path("ok").asBoolean());
            assertEquals("[INJECTED]", replies.get(2).payload().path("messages").path(0).path("content").asText());
            assertEquals("blocked by policy", replies.get(3).payload().path("intercept").asText());
        } finally {
            plugin.close();
        }
        assertNull(base.failure(), String.valueOf(base.failure()));
    }


    @Test
    void hookContextMemorySuspendDispatch() throws Exception {
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        java.util.List<Envelope> replies = java.util.Collections.synchronizedList(new java.util.ArrayList<>());
        base.start(sock -> {
            try {
                // ① on_context → 改写(只回 messages,内核 merge 保 tools)
                ObjectNode q1 = Json.MAPPER.createObjectNode().put("phase", "before");
                q1.set("messages", Json.MAPPER.createArrayNode()
                        .add(Json.MAPPER.createObjectNode().put("role", "user").put("content", "hi")));
                send(sock, request("q1", "hooks", "on_context", q1));
                replies.add(recv(sock));
                // ② on_memory_write source=model → 拒绝
                send(sock, request("q2", "hooks", "on_memory_write",
                        Json.MAPPER.createObjectNode().put("source", "model").put("key", "k").put("value", "v")));
                replies.add(recv(sock));
                // ③ on_memory_write source=engine → 放行
                send(sock, request("q3", "hooks", "on_memory_write",
                        Json.MAPPER.createObjectNode().put("source", "engine").put("key", "k").put("value", "v")));
                replies.add(recv(sock));
                // ④ on_memory_read → 过滤
                ObjectNode q4 = Json.MAPPER.createObjectNode().put("query", "q");
                q4.set("results", Json.MAPPER.createArrayNode().add("ok").add("secret"));
                send(sock, request("q4", "hooks", "on_memory_read", q4));
                replies.add(recv(sock));
                // ⑤⑥ suspend/resume → ok
                send(sock, request("q5", "hooks", "on_suspend",
                        Json.MAPPER.createObjectNode().put("reason", "approval")));
                replies.add(recv(sock));
                send(sock, request("q6", "hooks", "on_resume",
                        Json.MAPPER.createObjectNode().put("approved", true)));
                replies.add(recv(sock));
                done.countDown();
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        });
        java.util.List<String> calls = java.util.Collections.synchronizedList(new java.util.ArrayList<>());
        com.agentkit.sdk.spi.Hook hook = new com.agentkit.sdk.spi.Hook() {
            @Override public String onTool(CallContext ctx, String phase, String tool, String callId,
                                           JsonNode arguments, String resultPreview, boolean isError) {
                return null;
            }
            @Override public Object onContext(CallContext ctx, JsonNode messages, JsonNode tools, String statusBar) {
                calls.add("context");
                ObjectNode out = Json.MAPPER.createObjectNode();
                out.set("messages", Json.MAPPER.createArrayNode()
                        .add(Json.MAPPER.createObjectNode().put("role", "system").put("content", "[CTX]")));
                return out;
            }
            @Override public String onMemoryWrite(CallContext ctx, String source, String key, String value) {
                calls.add("memory_write:" + source);
                return "model".equals(source) ? "privacy" : null;
            }
            @Override public java.util.List<String> onMemoryRead(CallContext ctx, String query, java.util.List<String> results) {
                calls.add("memory_read");
                results.removeIf(r -> r.contains("secret"));
                return results;
            }
            @Override public void onSuspend(CallContext ctx, String reason) {
                calls.add("suspend");
            }
            @Override public void onResume(CallContext ctx, boolean approved) {
                calls.add("resume");
            }
        };
        PluginRuntime plugin = PluginRuntime.builder("t").hook(hook).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            Thread serve = new Thread(() -> {
                try {
                    plugin.serve();
                } catch (IOException ignored) {
                }
            });
            serve.setDaemon(true);
            serve.start();
            assertTrue(done.await(5, TimeUnit.SECONDS));
            assertEquals("[CTX]", replies.get(0).payload().path("messages").path(0).path("content").asText());
            assertEquals("privacy", replies.get(1).payload().path("intercept").asText());
            assertTrue(replies.get(2).payload().path("ok").asBoolean());
            assertEquals("ok", replies.get(3).payload().path("results").path(0).asText());
            assertEquals(1, replies.get(3).payload().path("results").size());
            assertTrue(replies.get(4).payload().path("ok").asBoolean());
            assertTrue(replies.get(5).payload().path("ok").asBoolean());
            assertEquals(java.util.List.of("context", "memory_write:model", "memory_write:engine",
                    "memory_read", "suspend", "resume"), calls);
        } finally {
            plugin.close();
        }
        assertNull(base.failure(), String.valueOf(base.failure()));
    }


    @Test
    void sevenSlotExtensionsRegisterAndDispatch() throws Exception {
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        java.util.List<Envelope> replies = java.util.Collections.synchronizedList(new java.util.ArrayList<>());
        base.start(sock -> {
            try {
                send(sock, request("q1", "planner", "plan",
                        Json.MAPPER.createObjectNode().put("goal", "build")));
                replies.add(recv(sock));
                send(sock, request("q2", "memory", "recall",
                        Json.MAPPER.createObjectNode().put("query", "email")));
                replies.add(recv(sock));
                send(sock, request("q3", "evals", "evaluate",
                        Json.MAPPER.createObjectNode().put("expected", "x").put("actual", "x")));
                replies.add(recv(sock));
                send(sock, request("q4", "sandbox", "exec",
                        Json.MAPPER.createObjectNode().put("command", "echo hi")));
                replies.add(recv(sock));
                ObjectNode q5 = Json.MAPPER.createObjectNode();
                q1Path(q5);
                send(sock, request("q5", "context", "assemble", q5));
                replies.add(recv(sock));
                send(sock, request("q6", "state_store", "load_run",
                        Json.MAPPER.createObjectNode().put("run_id", "r-1")));
                replies.add(recv(sock));
                send(sock, request("q7", "state_store", "save_run",
                        Json.MAPPER.createObjectNode().set("state",
                                Json.MAPPER.createObjectNode().put("run_id", "r-1"))));
                replies.add(recv(sock));
                done.countDown();
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        });
        com.agentkit.sdk.spi.Planner planner = goal -> java.util.List.of("step one", "step two");
        com.agentkit.sdk.spi.MemoryStore memory = new com.agentkit.sdk.spi.MemoryStore() {
            @Override public void remember(String key, String value) { }
            @Override public java.util.List<String> recall(String query) {
                return java.util.List.of("a@b.c");
            }
        };
        com.agentkit.sdk.spi.Evaluator evaluator = (expected, actual) ->
                new com.agentkit.sdk.spi.Evaluator.Report(expected.equals(actual), "match");
        com.agentkit.sdk.spi.Sandbox sandbox = command ->
                new com.agentkit.sdk.spi.Sandbox.ExecOutput("hi\n", "", 0);
        com.agentkit.sdk.spi.ContextAssembler context = (system, history, notes, budget) ->
                java.util.List.of(new Message(Role.SYSTEM, "[CTX]", List.of(), null), new Message(Role.USER, "hello", List.of(), null));
        com.agentkit.sdk.spi.StateStore stateStore = new com.agentkit.sdk.spi.StateStore() {
            @Override public void saveRun(JsonNode state) { }
            @Override public java.util.Optional<JsonNode> loadRun(String runId) {
                return java.util.Optional.of(Json.MAPPER.createObjectNode().put("run_id", runId));
            }
            @Override public void saveScratch(String sessionId, JsonNode scratch) { }
            @Override public JsonNode loadScratch(String sessionId) { return null; }
        };
        PluginRuntime plugin = PluginRuntime.builder("t")
                .planner(planner).memory(memory).evaluator(evaluator)
                .sandbox(sandbox).context(context).stateStore(stateStore)
                .build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            JsonNode hello = base.hello.get();
            java.util.List<String> slots = new java.util.ArrayList<>();
            hello.path("implements").forEach(n -> slots.add(n.path("slot").asText()));
            assertTrue(slots.containsAll(java.util.List.of("planner", "memory", "evals", "sandbox", "context", "state_store")),
                    String.valueOf(slots));
            Thread serve = new Thread(() -> {
                try {
                    plugin.serve();
                } catch (IOException ignored) {
                }
            });
            serve.setDaemon(true);
            serve.start();
            assertTrue(done.await(5, TimeUnit.SECONDS));
            assertEquals(2, replies.get(0).payload().path("steps").size());
            assertEquals("a@b.c", replies.get(1).payload().path("notes").path(0).asText());
            assertTrue(replies.get(2).payload().path("passed").asBoolean());
            assertEquals("hi", replies.get(3).payload().path("stdout").asText().trim());
            assertEquals("[CTX]", replies.get(4).payload().path("messages").path(0).path("content").asText());
            assertEquals("r-1", replies.get(5).payload().path("state").path("run_id").asText());
            assertTrue(replies.get(6).payload().path("ok").asBoolean());
        } finally {
            plugin.close();
        }
        assertNull(base.failure(), String.valueOf(base.failure()));
    }

    private static void q1Path(ObjectNode q5) {
        q5.put("system", (String) null);
        q5.set("messages", Json.MAPPER.createArrayNode()
                .add(Json.MAPPER.createObjectNode().put("role", "user").put("content", "hello")));
        q5.set("memory_notes", Json.MAPPER.createArrayNode());
        q5.put("budget_chars", 1000);
    }


    @Test
    void expiredDeadlineIsRejectedBeforeDispatch() throws Exception {
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        AtomicReference<Envelope> reply = new AtomicReference<>();
        base.start(sock -> {
            try {
                Envelope expired = new Envelope(1, "q1", Kind.REQUEST, "hooks", "on_tool", "t",
                        Json.MAPPER.createObjectNode().put("phase", "before").put("tool", "x"),
                        null, 1L);
                send(sock, expired);
                reply.set(recv(sock));
                done.countDown();
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        });
        com.agentkit.sdk.spi.Hook hook = (ctx, phase, tool, callId, args, preview, err) -> {
            throw new AssertionError("expired request must not reach hook");
        };
        PluginRuntime plugin = PluginRuntime.builder("t").hook(hook).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            Thread serve = new Thread(() -> {
                try {
                    plugin.serve();
                } catch (IOException ignored) {
                }
            });
            serve.setDaemon(true);
            serve.start();
            assertTrue(done.await(5, TimeUnit.SECONDS));
            assertEquals("deadline_exceeded", reply.get().error().code());
        } finally {
            plugin.close();
        }
        assertNull(base.failure(), String.valueOf(base.failure()));
    }

    @Test
    void unknownToolIsAnErrorResponseNotACrash() throws Exception {
        FakeBase base = new FakeBase();
        CountDownLatch done = new CountDownLatch(1);
        AtomicReference<Envelope> reply = new AtomicReference<>();
        base.start(sock -> {
            try {
                send(sock, request("q1", "tools", "invoke", Json.MAPPER.createObjectNode().put("name", "ghost")));
                reply.set(recv(sock));
                done.countDown();
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        });
        Tool real = new Tool() {
            @Override public ToolSpec spec() { return toolSpec("real"); }
            @Override public ToolResult invoke(CallContext ctx, JsonNode args) { return ToolResult.ok("x"); }
        };
        PluginRuntime plugin = PluginRuntime.builder("t").tool(real).build();
        try {
            plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
            Thread serve = new Thread(() -> {
                try {
                    plugin.serve();
                } catch (IOException ignored) {
                }
            });
            serve.setDaemon(true);
            serve.start();
            assertTrue(done.await(5, TimeUnit.SECONDS));
            assertEquals("unknown_tool", reply.get().error().code());
        } finally {
            plugin.close();
        }
        assertNull(base.failure(), String.valueOf(base.failure()));
    }


@Test
void incrementalHistoryIsRebuiltTransparently() throws Exception {
    List<List<Message>> providerSaw = new java.util.concurrent.CopyOnWriteArrayList<>();
    LlmProvider recorder = new LlmProvider() {
        @Override public String name() { return "t"; }
        @Override public LlmResponse complete(CallContext ctx, LlmRequest request) {
            providerSaw.add(request.messages());
            return new LlmResponse(Message.assistant("ok"));
        }
    };
    FakeBase base = new FakeBase();
    CountDownLatch done = new CountDownLatch(1);
    base.start(sock -> {
        try {
            ObjectNode full = Json.MAPPER.createObjectNode();
            full.putObject("history_base").put("id", "h1").put("count", 3).put("defining", true);
            full.set("messages", Json.MAPPER.valueToTree(List.of(
                    new Message(Role.SYSTEM, "sys", List.of(), null), new Message(Role.USER, "go", List.of(), null), Message.assistant("hi"))));
            full.putArray("tools");
            send(sock, request("q1", "llm", "complete", full));
            recv(sock); // 内核对 llm 是串行调用：逐个请求-响应，避免缓存竞态

            ObjectNode incr = Json.MAPPER.createObjectNode();
            incr.putObject("history_base").put("id", "h1").put("count", 3);
            incr.set("messages", Json.MAPPER.valueToTree(List.of(
                    new Message(Role.TOOL, "tool said", List.of(), "c1"))));
            incr.putArray("tools");
            send(sock, request("q2", "llm", "complete", incr));
            recv(sock);

            ObjectNode miss = Json.MAPPER.createObjectNode();
            miss.putObject("history_base").put("id", "hX").put("count", 3);
            miss.set("messages", Json.MAPPER.valueToTree(List.of(new Message(Role.USER, "new", List.of(), null))));
            miss.putArray("tools");
            send(sock, request("q3", "llm", "complete", miss));
            recv(sock);
            done.countDown();
        } catch (IOException e) {
            throw new RuntimeException(e);
        }
    });

    PluginRuntime plugin = PluginRuntime.builder("t").llm(recorder).build();
    try {
        plugin.connect("127.0.0.1", base.socket().getLocalPort(), null, 3000);
        Thread serve = new Thread(() -> {
            try {
                plugin.serve();
            } catch (IOException ignored) {
            }
        });
        serve.setDaemon(true);
        serve.start();
        assertTrue(done.await(5, TimeUnit.SECONDS));
        assertEquals(2, providerSaw.size(), "第三次的 history_miss 不应到达模型层");
        assertEquals(3, providerSaw.get(0).size(), "定义性全量原样到达");
        assertEquals(4, providerSaw.get(1).size(), "增量后缀拼在缓存基准之后");
        assertEquals("tool", providerSaw.get(1).get(3).role().wire());
    } finally {
        plugin.close();
    }
    assertNull(base.failure(), String.valueOf(base.failure()));
}
}
