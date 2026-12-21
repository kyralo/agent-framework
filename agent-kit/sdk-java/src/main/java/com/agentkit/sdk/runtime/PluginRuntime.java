package com.agentkit.sdk.runtime;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.LlmRequest;
import com.agentkit.sdk.model.Message;
import com.agentkit.sdk.model.LlmResponse;
import com.agentkit.sdk.model.ToolCallDelta;
import com.agentkit.sdk.model.ToolResult;
import com.agentkit.sdk.model.ToolSpec;
import com.agentkit.sdk.protocol.Envelope;
import com.agentkit.sdk.protocol.FrameCodec;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.protocol.Kind;
import com.agentkit.sdk.spi.DeltaEmitter;
import com.agentkit.sdk.spi.LlmProvider;
import com.agentkit.sdk.spi.Slot;
import com.agentkit.sdk.spi.Tool;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * 对外扩展层的运行时：把业务实现的抽象接口，经消息管线挂到骨架对应槽位上。
 *
 * <p>通常不直接使用：由入口类 {@link AgentKit} 拉起基座后调用 {@link #connect} 与 {@link #serve}。
 * 握手时上报"实现了哪些槽位"与管线能力，基座按 manifest.json 校验，未注册的会被拒绝。
 *
 * <p>调用是多路复用的：读循环只收帧，每个请求交给线程池并发执行（上限 {@code max_in_flight}），
 * 响应写出统一加锁。内核超时后会发 cancel 帧，对应的 {@link CallContext} 被标记为已取消，
 * 长任务轮询 {@link CallContext#cancelled()} 提前退出。声明
 * {@link LlmProvider#streaming()} 的模型层可以经 {@link DeltaEmitter} 发流式增量。
 *
 * <p>当前管线已接通的槽位：{@code llm}（replace）与 {@code tools}（add）。
 */
public final class PluginRuntime {
    private final String name;
    private final String version;
    private final LlmProvider llm;
    private final Map<String, Tool> tools;
    private final com.agentkit.sdk.spi.PermissionPolicy permission;
    private final java.util.List<com.agentkit.sdk.spi.Hook> hooks;
    private final com.agentkit.sdk.spi.ContextAssembler context;
    private final com.agentkit.sdk.spi.Planner planner;
    private final com.agentkit.sdk.spi.Tracer tracer;
    private final com.agentkit.sdk.spi.Evaluator evaluator;
    private final com.agentkit.sdk.spi.Guardrail guardrail;
    private final com.agentkit.sdk.spi.MemoryStore memory;
    private final com.agentkit.sdk.spi.Sandbox sandbox;
    private final com.agentkit.sdk.spi.StateStore stateStore;
    private final int maxInFlight;

    private Socket socket;
    private InputStream in;
    private OutputStream out;
    private String token;
    private ExecutorService executor;
    /** 请求 id -> 它的调用上下文；cancel 帧据此标记取消。 */
    private final Map<String, CallContext> active = new ConcurrentHashMap<>();
    /** 增量历史的基准缓存：基准 id -> 完整消息列表（LRU，最多 8 条基准线）。 */
    private final Map<String, List<Message>> historyCache =
            new LinkedHashMap<>(16, 0.75f, true) {
                @Override
                protected boolean removeEldestEntry(Map.Entry<String, List<Message>> eldest) {
                    return size() > 8;
                }
            };

    private PluginRuntime(Builder b) {
        this.name = b.name;
        this.version = b.version;
        this.llm = b.llm;
        this.tools = Map.copyOf(b.tools);
        this.permission = b.permission;
        this.hooks = List.copyOf(b.hooks);
        this.context = b.context;
        this.planner = b.planner;
        this.tracer = b.tracer;
        this.evaluator = b.evaluator;
        this.guardrail = b.guardrail;
        this.memory = b.memory;
        this.sandbox = b.sandbox;
        this.stateStore = b.stateStore;
        this.maxInFlight = b.maxInFlight;
    }

    public static Builder builder(String name) {
        return new Builder(name);
    }

    public static final class Builder {
        private final String name;
        private String version = "0.0.0";
        private LlmProvider llm;
        private com.agentkit.sdk.spi.PermissionPolicy permission;
        private final java.util.List<com.agentkit.sdk.spi.Hook> hooks = new java.util.ArrayList<>();
        private com.agentkit.sdk.spi.ContextAssembler context;
        private com.agentkit.sdk.spi.Planner planner;
        private com.agentkit.sdk.spi.Tracer tracer;
        private com.agentkit.sdk.spi.Evaluator evaluator;
        private com.agentkit.sdk.spi.Guardrail guardrail;
        private com.agentkit.sdk.spi.MemoryStore memory;
        private com.agentkit.sdk.spi.Sandbox sandbox;
        private com.agentkit.sdk.spi.StateStore stateStore;
        private final Map<String, Tool> tools = new LinkedHashMap<>();
        private int maxInFlight = 8;

        private Builder(String name) {
            this.name = name;
        }

        public Builder version(String version) {
            this.version = version;
            return this;
        }

        /** 替换骨架的模型层。 */
        public Builder llm(LlmProvider llm) {
            this.llm = llm;
            return this;
        }

        /** 权限策略(replace 槽位,fail-closed)。 */
        public Builder permission(com.agentkit.sdk.spi.PermissionPolicy permission) {
            this.permission = permission;
            return this;
        }

        /** 添加拦截 hook(intercept 槽位,fail-open)。 */
        public Builder hook(com.agentkit.sdk.spi.Hook hook) {
            hooks.add(hook);
            return this;
        }

        /** 替换上下文组装器（replace 槽位；内核侧 fail-open 回退内置组装器）。 */
        public Builder context(com.agentkit.sdk.spi.ContextAssembler context) {
            this.context = context;
            return this;
        }

        /** 替换任务规划器（replace 槽位；错误透传）。 */
        public Builder planner(com.agentkit.sdk.spi.Planner planner) {
            this.planner = planner;
            return this;
        }

        /** 替换追踪器（replace 槽位；fail-open）。 */
        public Builder tracer(com.agentkit.sdk.spi.Tracer tracer) {
            this.tracer = tracer;
            return this;
        }

        /** 替换评测器（replace 槽位；fail-closed）。 */
        public Builder evaluator(com.agentkit.sdk.spi.Evaluator evaluator) {
            this.evaluator = evaluator;
            return this;
        }

        /** 内容策略（add 槽位；fail-closed、内核跨插件并行）。 */
        public Builder guardrail(com.agentkit.sdk.spi.Guardrail guardrail) {
            this.guardrail = guardrail;
            return this;
        }

        /** 替换记忆存储（replace 槽位；错误透传）。 */
        public Builder memory(com.agentkit.sdk.spi.MemoryStore memory) {
            this.memory = memory;
            return this;
        }

        /** 替换沙箱（replace 槽位；内核注册 run_command 工具）。 */
        public Builder sandbox(com.agentkit.sdk.spi.Sandbox sandbox) {
            this.sandbox = sandbox;
            return this;
        }

        /** 替换状态存储（replace 槽位；错误透传，实现须自行容灾）。 */
        public Builder stateStore(com.agentkit.sdk.spi.StateStore stateStore) {
            this.stateStore = stateStore;
            return this;
        }

        /** 向骨架新增一个工具。 */
        public Builder tool(Tool tool) {
            String toolName = tool.spec().name();
            if (tools.putIfAbsent(toolName, tool) != null) {
                throw new IllegalArgumentException("duplicate tool name: " + toolName);
            }
            return this;
        }

        /** 可同时处理的请求数（握手时上报，内核据此限流）。 */
        public Builder maxInFlight(int maxInFlight) {
            this.maxInFlight = Math.max(1, maxInFlight);
            return this;
        }

        public PluginRuntime build() {
            if (llm == null && tools.isEmpty() && permission == null && hooks.isEmpty() && context == null && planner == null && tracer == null && evaluator == null && guardrail == null && memory == null && sandbox == null && stateStore == null) {
                throw new IllegalStateException("nothing to register: set llm(), tool(), permission(), hook() or any slot extension");
            }
            return new PluginRuntime(this);
        }
    }

    /**
     * 连接基座并握手。
     *
     * @param token 基座启动口令（由 {@link AgentKit} 生成并经环境变量交给基座）；没有口令的基座传 null
     */
    public void connect(String host, int port, String token, long retryForMillis)
            throws IOException, InterruptedException {
        connect(host, port, token, retryForMillis, false, false);
    }

    /** tls=true 时用语言原生 TLS 包裹（自签名证书可开 tlsInsecure）。 */
    public void connect(String host, int port, String token, long retryForMillis,
                        boolean tls, boolean tlsInsecure)
            throws IOException, InterruptedException {
        this.token = token;
        long deadline = System.currentTimeMillis() + retryForMillis;
        while (true) {
            try {
                Socket raw = new Socket();
                raw.connect(new InetSocketAddress(host, port), 1000);
                raw.setTcpNoDelay(true);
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
                    socket = factory.createSocket(raw, host, port, true);
                } else {
                    socket = raw;
                }
                break;
            } catch (IOException e) {
                if (System.currentTimeMillis() >= deadline) throw e;
                Thread.sleep(100);
            }
        }
        in = new BufferedInputStream(socket.getInputStream(), 64 * 1024);
        out = new BufferedOutputStream(socket.getOutputStream(), 64 * 1024);
        handshake();
    }

    private void handshake() throws IOException {
        ObjectNode hello = Json.MAPPER.createObjectNode();
        hello.put("protocol", Envelope.VERSION);
        hello.put("role", "plugin");
        hello.put("plugin", name);
        hello.put("version", version);
        if (token != null) hello.put("token", token);
        // 管线能力：多路复用与取消由运行时自身保证；流式取决于模型层是否声明。
        ObjectNode caps = hello.putObject("capabilities");
        caps.put("multiplex", true);
        caps.put("cancel", true);
        caps.put("streaming", llm != null && llm.streaming());
        caps.put("incremental_history", true);
        caps.put("heartbeat", true);
        hello.put("max_in_flight", maxInFlight);
        ArrayNode implementsArr = hello.putArray("implements");

        if (llm != null) {
            implementsArr.add(slotNode(LlmProvider.class));
        }
        if (permission != null) {
            implementsArr.add(slotNode(com.agentkit.sdk.spi.PermissionPolicy.class));
        }
        for (com.agentkit.sdk.spi.Hook h : hooks) {
            implementsArr.add(slotNode(com.agentkit.sdk.spi.Hook.class));
        }
        if (context != null) implementsArr.add(slotNode(com.agentkit.sdk.spi.ContextAssembler.class));
        if (planner != null) implementsArr.add(slotNode(com.agentkit.sdk.spi.Planner.class));
        if (tracer != null) implementsArr.add(slotNode(com.agentkit.sdk.spi.Tracer.class));
        if (evaluator != null) implementsArr.add(slotNode(com.agentkit.sdk.spi.Evaluator.class));
        if (guardrail != null) implementsArr.add(slotNode(com.agentkit.sdk.spi.Guardrail.class));
        if (memory != null) implementsArr.add(slotNode(com.agentkit.sdk.spi.MemoryStore.class));
        if (sandbox != null) implementsArr.add(slotNode(com.agentkit.sdk.spi.Sandbox.class));
        if (stateStore != null) implementsArr.add(slotNode(com.agentkit.sdk.spi.StateStore.class));
        if (!tools.isEmpty()) {
            ObjectNode node = slotNode(Tool.class);
            ArrayNode specs = node.putArray("tools");
            for (Tool t : tools.values()) {
                specs.add(Json.MAPPER.valueToTree(t.spec()));
            }
            implementsArr.add(node);
        }

        FrameCodec.write(out, Envelope.hello("hello-1", hello));
        Envelope ack = FrameCodec.read(in);
        if (ack == null || ack.kind() != Kind.HELLO_ACK) {
            throw new IOException("handshake failed: expected hello_ack");
        }
        if (ack.payload().hasNonNull("error")) {
            throw new IOException("handshake refused: " + ack.payload().path("error").asText());
        }
        for (JsonNode r : ack.payload().path("rejected")) {
            System.err.println("[plugin " + name + "] slot rejected: " + r.path("slot").asText()
                    + " - " + r.path("reason").asText());
        }
        if (ack.payload().path("accepted").isEmpty()) {
            throw new IOException("handshake failed: no slot accepted (check manifest.json)");
        }
        for (JsonNode a : ack.payload().path("accepted")) {
            System.err.println("[plugin " + name + "] slot accepted: " + a.path("slot").asText()
                    + " (" + a.path("mode").asText() + ")");
        }
    }

    private static ObjectNode slotNode(Class<?> spi) {
        Slot slot = spi.getAnnotation(Slot.class);
        ObjectNode n = Json.MAPPER.createObjectNode();
        n.put("slot", slot.name());
        n.put("mode", slot.mode().wire());
        return n;
    }

    /**
     * 处理内核发来的请求，直到连接关闭。读循环只收帧：
     * request 交给线程池并发执行，cancel 标记对应的调用上下文，ping 立即回 pong。
     */
    public void serve() throws IOException {
        // 使用按 maxInFlight 有界的线程池（与 Python SDK 一致），避免突发请求创建无界线程。
        executor = Executors.newFixedThreadPool(maxInFlight, r -> {
            Thread t = new Thread(r, "agentkit-plugin-worker");
            t.setDaemon(true);
            return t;
        });
        try {
            Envelope frame;
            while ((frame = FrameCodec.read(in)) != null) {
                final Envelope f = frame;
                // 请求与它所属的连接绑定：重连后旧请求的响应只写旧流（已关闭则丢弃），
                // 不能插进新连接的握手帧流。
                final java.io.OutputStream connOut = out;
                if (f.kind() == Kind.REQUEST) {
                    executor.execute(() -> handle(f, connOut));
                } else if (f.kind() == Kind.CANCEL) {
                    CallContext ctx = active.get(f.id());
                    if (ctx != null) {
                        ctx.markCancelled();
                    }
                } else if (f.kind() == Kind.PING) {
                    synchronized (connOut) {
                        try {
                            FrameCodec.write(connOut, Envelope.pong(f.id()));
                        } catch (IOException ignored) {
                            // 连接已关闭
                        }
                    }
                }
            }
        } finally {
            executor.shutdownNow();
        }
    }

    /** 单个请求的完整处理：注册上下文（供取消）-> 分发 -> 统一加锁写出响应。 */
    private void handle(Envelope req, java.io.OutputStream connOut) {
        java.util.List<String> roles = new java.util.ArrayList<>();
        for (JsonNode r : req.payload().path("roles")) {
            roles.add(r.asText());
        }
        CallContext ctx = new CallContext(req.traceId(),
                req.payload().path("run_id").asText(""),
                req.payload().path("idempotency_key").asText(""),
                roles);
        active.put(req.id(), ctx);
        try {
            Envelope reply = dispatch(req, ctx, connOut);
            synchronized (connOut) {
                FrameCodec.write(connOut, reply);
            }
        } catch (Exception e) {
            synchronized (connOut) {
                try {
                    FrameCodec.write(connOut, Envelope.failure(req.id(), req.traceId(), "plugin_error", String.valueOf(e)));
                } catch (IOException ignored) {
                    // 连接已关闭
                }
            }
        } finally {
            active.remove(req.id());
        }
    }

    /**
     * 增量历史传输：请求带 {@code history_base} 时，{@code messages} 只是基准之后的新增后缀，
     * 用缓存重建全量再交给模型层（业务实现零感知）。定义性全量发送（count == messages.len）
     * 建立基准；缓存未命中回 {@code history_miss}，内核会全量重发。
     */
    private List<Message> rebuildMessages(JsonNode payload, List<Message> sent) throws IOException {
        JsonNode hb = payload.path("history_base");
        if (!hb.isObject() || !hb.hasNonNull("id")) {
            return sent;
        }
        String id = hb.get("id").asText();
        int count = hb.get("count").asInt();
        boolean defining = hb.path("defining").asBoolean(false);
        synchronized (historyCache) {
            List<Message> base = historyCache.get(id);
            List<Message> full;
            if (defining) {
                full = sent; // 定义性全量：messages 即基准
            } else if (base != null && base.size() == count) {
                full = new ArrayList<>(base);
                full.addAll(sent);
            } else {
                throw new AgentException("history_miss", "unknown history base " + id);
            }
            historyCache.put(id, full);
            return full;
        }
    }

    private LlmRequest rebuildHistory(Envelope req) throws IOException {
        LlmRequest sent = Json.MAPPER.treeToValue(req.payload(), LlmRequest.class);
        List<Message> full = rebuildMessages(req.payload(), sent.messages());
        // status_bar/params/response_format 不进历史缓存：它们是每步独立字段，重建时原样带上。
        return new LlmRequest(full, sent.tools(), sent.statusBar(), sent.params(), sent.responseFormat());
    }

    private Envelope dispatch(Envelope req, CallContext ctx, java.io.OutputStream connOut) throws Exception {
        if (req.deadlineMs() != null && System.currentTimeMillis() > req.deadlineMs()) {
            return Envelope.failure(req.id(), req.traceId(), "deadline_exceeded",
                    "request deadline passed before dispatch");
        }
        if ("llm".equals(req.slot()) && "complete".equals(req.method()) && llm != null) {
            LlmRequest request = rebuildHistory(req);
            if (llm.streaming()) {
                // 增量在生成的同时直接写出（同一工作线程，顺序天然保持），最终响应最后写出。
                AtomicInteger seq = new AtomicInteger();
                DeltaEmitter live = new DeltaEmitter() {
                    private void send(ObjectNode payload) throws IOException {
                        payload.put("seq", seq.getAndIncrement());
                        synchronized (connOut) {
                            FrameCodec.write(connOut, Envelope.event(req.id(), "llm.delta", payload));
                        }
                    }
                    @Override public void text(String text) throws IOException {
                        send(Json.MAPPER.createObjectNode().put("text", text));
                    }
                    @Override public void reasoning(String delta) throws IOException {
                        send(Json.MAPPER.createObjectNode().put("reasoning", delta));
                    }
                    @Override public void toolCall(ToolCallDelta delta) throws IOException {
                        send(Json.MAPPER.createObjectNode().set("tool_call", Json.MAPPER.valueToTree(delta)));
                    }
                };
                LlmResponse resp = llm.complete(ctx, request, live);
                return Envelope.response(req.id(), req.traceId(), Json.MAPPER.valueToTree(resp));
            }
            LlmResponse resp = llm.complete(ctx, request);
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.valueToTree(resp));
        }
        if ("permission".equals(req.slot()) && "check".equals(req.method()) && permission != null) {
            JsonNode p = req.payload();
            var d = permission.check(ctx,
                    p.path("tool").asText(""),
                    p.path("side_effect").asText("read"),
                    p.path("args"));
            ObjectNode out = Json.MAPPER.createObjectNode();
            out.put("decision", d.verdict().name().toLowerCase());
            if (d.reason() != null) out.put("reason", d.reason());
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("hooks".equals(req.slot()) && "on_run".equals(req.method())) {
            JsonNode hp = req.payload();
            for (com.agentkit.sdk.spi.Hook h : hooks) {
                String r = h.onRun(ctx, hp.path("phase").asText(""),
                        hp.path("input").asText(""), hp.path("status").asText(""),
                        hp.path("steps").asInt(0), hp.path("answer_preview").asText(""));
                if (r != null && "before".equals(hp.path("phase").asText())) {
                    return Envelope.response(req.id(), req.traceId(),
                            Json.MAPPER.createObjectNode().put("intercept", r));
                }
            }
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("hooks".equals(req.slot()) && "on_llm".equals(req.method())) {
            JsonNode hp = req.payload();
            for (com.agentkit.sdk.spi.Hook h : hooks) {
                Object r = h.onLlm(ctx, hp.path("phase").asText(""),
                        hp.path("messages"), hp.path("tools"), hp.path("response_preview").asText(""));
                if ("before".equals(hp.path("phase").asText())) {
                    if (r instanceof String s) {
                        return Envelope.response(req.id(), req.traceId(),
                                Json.MAPPER.createObjectNode().put("intercept", s));
                    }
                    if (r instanceof ObjectNode o && o.has("messages")) {
                        return Envelope.response(req.id(), req.traceId(), o);
                    }
                }
            }
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("hooks".equals(req.slot()) && "on_tool".equals(req.method())) {
            JsonNode hp = req.payload();
            for (com.agentkit.sdk.spi.Hook h : hooks) {
                String r = h.onTool(ctx, hp.path("phase").asText(""),
                        hp.path("tool").asText(""), hp.path("call_id").asText(""),
                        hp.path("arguments"), hp.path("content_preview").asText(""),
                        hp.path("is_error").asBoolean(false));
                if (r != null && "before".equals(hp.path("phase").asText())) {
                    return Envelope.response(req.id(), req.traceId(),
                            Json.MAPPER.createObjectNode().put("intercept", r));
                }
            }
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("tools".equals(req.slot()) && "invoke".equals(req.method())) {
            String toolName = req.payload().path("name").asText();
            Tool tool = tools.get(toolName);
            if (tool == null) {
                return Envelope.failure(req.id(), req.traceId(), "unknown_tool", "no such tool: " + toolName);
            }
            ToolResult result = tool.invoke(ctx, req.payload().path("arguments"));
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.valueToTree(result));
        }
        if ("context".equals(req.slot()) && "assemble".equals(req.method())) {
            JsonNode hp = req.payload();
            List<Message> rawHistory = new java.util.ArrayList<>();
            hp.path("messages").forEach(n -> rawHistory.add(Json.MAPPER.convertValue(n, Message.class)));
            List<Message> history = rebuildMessages(hp, rawHistory);
            List<String> notes = new java.util.ArrayList<>();
            hp.path("memory_notes").forEach(n -> notes.add(n.asText("")));
            String system = hp.path("system").isTextual() ? hp.path("system").asText() : null;
            List<Message> assembled = context.assemble(system, history, notes, hp.path("budget_chars").asLong(0));
            ObjectNode out = Json.MAPPER.createObjectNode();
            var arr = out.putArray("messages");
            assembled.forEach(m -> arr.add(Json.MAPPER.valueToTree(m)));
            // 压缩报告计数由 SDK 侧实现不产出(置 0)——需要上报压缩统计的扩展直接实现内核协议
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("planner".equals(req.slot()) && "plan".equals(req.method())) {
            java.util.List<String> steps = planner.plan(req.payload().path("goal").asText(""));
            ObjectNode out = Json.MAPPER.createObjectNode();
            var arr = out.putArray("steps");
            steps.forEach(arr::add);
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("tracer".equals(req.slot()) && "span".equals(req.method())) {
            tracer.span(ctx, req.payload().path("name").asText(""), req.payload().path("detail").asText(""));
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("guardrails".equals(req.slot()) && "check".equals(req.method()) && guardrail != null) {
            com.agentkit.sdk.spi.Guardrail.Verdict v = guardrail.check(ctx,
                    req.payload().path("stage").asText(""), req.payload().path("payload"));
            String verdict = v == null ? "" : v.verdict();
            if (!"allow".equals(verdict) && !"block".equals(verdict)) {
                return Envelope.failure(req.id(), req.traceId(), "bad_verdict",
                        "guardrail must return allow|block");
            }
            ObjectNode out = Json.MAPPER.createObjectNode().put("verdict", verdict);
            out.put("reason", v.reason() == null ? "" : v.reason());
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("evals".equals(req.slot()) && "evaluate".equals(req.method())) {
            com.agentkit.sdk.spi.Evaluator.Report r = evaluator.evaluate(
                    req.payload().path("expected").asText(""), req.payload().path("actual").asText(""));
            ObjectNode out = Json.MAPPER.createObjectNode().put("passed", r.passed());
            if (r.detail() != null) out.put("detail", r.detail());
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("memory".equals(req.slot()) && "remember".equals(req.method())) {
            memory.remember(req.payload().path("key").asText(""), req.payload().path("value").asText(""));
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("memory".equals(req.slot()) && "recall".equals(req.method())) {
            java.util.List<String> notes = memory.recall(req.payload().path("query").asText(""));
            ObjectNode out = Json.MAPPER.createObjectNode();
            var arr = out.putArray("notes");
            notes.forEach(arr::add);
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("sandbox".equals(req.slot()) && "exec".equals(req.method())) {
            try {
                com.agentkit.sdk.spi.Sandbox.ExecOutput o = sandbox.exec(req.payload().path("command").asText(""));
                ObjectNode out = Json.MAPPER.createObjectNode()
                        .put("stdout", o.stdout()).put("stderr", o.stderr()).put("exit_code", o.exitCode());
                return Envelope.response(req.id(), req.traceId(), out);
            } catch (Exception e) {
                return Envelope.failure(req.id(), req.traceId(), "sandbox_error", String.valueOf(e.getMessage()));
            }
        }
        if ("state_store".equals(req.slot()) && "save_run".equals(req.method())) {
            stateStore.saveRun(req.payload().path("state"));
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("state_store".equals(req.slot()) && "load_run".equals(req.method())) {
            java.util.Optional<JsonNode> found = stateStore.loadRun(req.payload().path("run_id").asText(""));
            ObjectNode out = Json.MAPPER.createObjectNode();
            found.ifPresent(n -> out.set("state", n));
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("state_store".equals(req.slot()) && "save_scratch".equals(req.method())) {
            stateStore.saveScratch(req.payload().path("session_id").asText(""), req.payload().path("scratch"));
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("state_store".equals(req.slot()) && "load_scratch".equals(req.method())) {
            JsonNode scratch = stateStore.loadScratch(req.payload().path("session_id").asText(""));
            ObjectNode out = Json.MAPPER.createObjectNode();
            if (scratch != null) out.set("scratch", scratch);
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("hooks".equals(req.slot()) && "on_context".equals(req.method())) {
            JsonNode hp = req.payload();
            for (com.agentkit.sdk.spi.Hook h : hooks) {
                Object r = h.onContext(ctx, hp.path("messages"), hp.path("tools"), hp.path("status_bar").asText(""));
                if ("before".equals(hp.path("phase").asText())) {
                    if (r instanceof String s) {
                        return Envelope.response(req.id(), req.traceId(),
                                Json.MAPPER.createObjectNode().put("intercept", s));
                    }
                    if (r instanceof ObjectNode o && o.has("messages")) {
                        return Envelope.response(req.id(), req.traceId(), o);
                    }
                }
            }
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("hooks".equals(req.slot()) && "on_memory_write".equals(req.method())) {
            JsonNode hp = req.payload();
            for (com.agentkit.sdk.spi.Hook h : hooks) {
                String r = h.onMemoryWrite(ctx, hp.path("source").asText(""),
                        hp.path("key").asText(""), hp.path("value").asText(""));
                if (r != null) {
                    return Envelope.response(req.id(), req.traceId(),
                            Json.MAPPER.createObjectNode().put("intercept", r));
                }
            }
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("hooks".equals(req.slot()) && "on_memory_read".equals(req.method())) {
            JsonNode hp = req.payload();
            java.util.List<String> initial = new java.util.ArrayList<>();
            hp.path("results").forEach(n -> initial.add(n.asText("")));
            java.util.List<String> results = initial;
            for (com.agentkit.sdk.spi.Hook h : hooks) {
                java.util.List<String> filtered = h.onMemoryRead(ctx, hp.path("query").asText(""), results);
                if (filtered != null) {
                    results = filtered;
                }
            }
            ObjectNode out = Json.MAPPER.createObjectNode();
            var arr = out.putArray("results");
            results.forEach(arr::add);
            return Envelope.response(req.id(), req.traceId(), out);
        }
        if ("hooks".equals(req.slot()) && "on_suspend".equals(req.method())) {
            for (com.agentkit.sdk.spi.Hook h : hooks) {
                h.onSuspend(ctx, req.payload().path("reason").asText(""));
            }
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        if ("hooks".equals(req.slot()) && "on_resume".equals(req.method())) {
            for (com.agentkit.sdk.spi.Hook h : hooks) {
                h.onResume(ctx, req.payload().path("approved").asBoolean(false));
            }
            return Envelope.response(req.id(), req.traceId(), Json.MAPPER.createObjectNode().put("ok", true));
        }
        return Envelope.failure(req.id(), req.traceId(), "unsupported", req.slot() + "." + req.method());
    }

    public void close() {
        try {
            if (socket != null) socket.close();
        } catch (IOException ignored) {
            // 关闭时的错误无需处理
        }
        if (executor != null) {
            executor.shutdownNow();
        }
    }

    /** 便于演示与测试：本插件声明的工具规格。 */
    public Map<String, ToolSpec> toolSpecs() {
        Map<String, ToolSpec> m = new LinkedHashMap<>();
        tools.forEach((k, v) -> m.put(k, v.spec()));
        return m;
    }
}
