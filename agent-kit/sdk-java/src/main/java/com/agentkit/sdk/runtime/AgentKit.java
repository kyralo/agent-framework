package com.agentkit.sdk.runtime;

import com.agentkit.sdk.protocol.Json;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * 应用入口：Java 进程拉起 Rust 基座，注册扩展实现，并驱动基座执行任务。
 *
 * <pre>{@code
 * PluginRuntime plugin = PluginRuntime.builder("my-plugin").llm(new MyLlm()).build();
 * try (AgentKit kit = AgentKit.builder().manifest(Path.of("manifest.json")).plugin(plugin).start()) {
 *     System.out.println(kit.run("greet Alice").answer());
 * }
 * }</pre>
 *
 * <p>生命周期：start() 拉起基座子进程（带随机口令）-> 读到 READY 行拿到端口 -> 扩展连入 ->
 * 控制连接连入。close() 请求基座退出并回收子进程；Java 进程被强杀时，基座因 stdin 管道关闭而自行退出。
 */
public final class AgentKit implements AutoCloseable {
    private final Process base;
    private final PluginRuntime plugin;
    private final ControlClient control;
    private final java.util.concurrent.atomic.AtomicBoolean closing;
    private volatile boolean closed;

    private AgentKit(Process base, PluginRuntime plugin, ControlClient control,
                     java.util.concurrent.atomic.AtomicBoolean closing) {
        this.base = base;
        this.plugin = plugin;
        this.control = control;
        this.closing = closing;
    }

    public static Builder builder() {
        return new Builder();
    }

    public static final class Builder {
        private Path manifest;
        private Path baseBinary;
        private PluginRuntime plugin;
        private Duration startupTimeout = Duration.ofSeconds(15);
        private boolean tls;
        private boolean tlsInsecure;

        /** 能力清单 manifest.json。 */
        public Builder manifest(Path manifest) {
            this.manifest = manifest;
            return this;
        }

        /** Rust 基座可执行文件；缺省读系统属性 agentkit.base，再读环境变量 AGENT_KIT_BASE。 */
        public Builder base(Path baseBinary) {
            this.baseBinary = baseBinary;
            return this;
        }

        /** 本应用提供的扩展实现；清单里要注册同名插件。不提供则只用基座的内置实现。 */
        public Builder plugin(PluginRuntime plugin) {
            this.plugin = plugin;
            return this;
        }

        public Builder startupTimeout(Duration timeout) {
            this.startupTimeout = timeout;
            return this;
        }

        /** 基座 TLS（基座侧需 AGENT_KIT_TLS_CERT/KEY）。 */
        public Builder tls(boolean tls) {
            this.tls = tls;
            return this;
        }

        /** 自签名证书跳过校验（仅开发用）。 */
        public Builder tlsInsecure(boolean insecure) {
            this.tlsInsecure = insecure;
            return this;
        }

        public AgentKit start() throws IOException, InterruptedException {
            if (manifest == null) throw new IllegalStateException("manifest(...) is required");
            if (!Files.isRegularFile(manifest)) throw new IOException("manifest not found: " + manifest);
            Path binary = resolveBase();

            String token = UUID.randomUUID().toString();
            ProcessBuilder pb = new ProcessBuilder(
                    binary.toString(), "serve",
                    "--manifest", manifest.toString(),
                    "--listen", "127.0.0.1:0",
                    "--exit-on-stdin-eof");
            pb.environment().put("AGENT_KIT_TOKEN", token);
            pb.redirectError(ProcessBuilder.Redirect.INHERIT);
            Process proc = pb.start();

            try {
                String addr = awaitReady(proc);
                int colon = addr.lastIndexOf(':');
                String host = addr.substring(0, colon);
                int port = Integer.parseInt(addr.substring(colon + 1));

                java.util.concurrent.atomic.AtomicBoolean closing =
                        new java.util.concurrent.atomic.AtomicBoolean(false);
                if (plugin != null) {
                    plugin.connect(host, port, token, 5_000, tls, tlsInsecure);
                    Thread serveThread = new Thread(
                            () -> serveWithReconnect(plugin, host, port, token, tls, tlsInsecure, proc, closing),
                            "agentkit-plugin");
                    serveThread.setDaemon(true);
                    serveThread.start();
                }
                ControlClient control = ControlClient.connect(host, port, token, tls, tlsInsecure);
                return new AgentKit(proc, plugin, control, closing);
            } catch (IOException | InterruptedException | RuntimeException e) {
                proc.destroyForcibly();
                throw e;
            }
        }

        private Path resolveBase() throws IOException {
            Path p = baseBinary;
            if (p == null && System.getProperty("agentkit.base") != null) p = Path.of(System.getProperty("agentkit.base"));
            if (p == null && System.getenv("AGENT_KIT_BASE") != null) p = Path.of(System.getenv("AGENT_KIT_BASE"));
            if (p == null) {
                throw new IllegalStateException(
                        "Rust base binary not configured: use base(...), -Dagentkit.base=... or AGENT_KIT_BASE");
            }
            if (!Files.isExecutable(p)) throw new IOException("base binary not found or not executable: " + p);
            return p;
        }

        private String awaitReady(Process proc) throws IOException, InterruptedException {
            CompletableFuture<String> ready = new CompletableFuture<>();
            Thread reader = new Thread(() -> {
                try (BufferedReader r = new BufferedReader(
                        new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
                    String line;
                    while ((line = r.readLine()) != null) {
                        if (line.startsWith("AGENT_KIT_READY ")) {
                            ready.complete(line.substring("AGENT_KIT_READY ".length()).trim());
                        } else {
                            System.err.println("[base stdout] " + line);
                        }
                    }
                    ready.completeExceptionally(new IOException("base exited before it was ready"));
                } catch (IOException e) {
                    ready.completeExceptionally(e);
                }
            }, "agentkit-base-stdout");
            reader.setDaemon(true);
            reader.start();
            try {
                return ready.get(startupTimeout.toMillis(), TimeUnit.MILLISECONDS);
            } catch (TimeoutException e) {
                throw new IOException("base did not become ready within " + startupTimeout);
            } catch (ExecutionException e) {
                throw new IOException(e.getCause().getMessage(), e.getCause());
            }
        }
    }

    /**
     * 插件服务循环：连接断开（心跳超时/传输错误）后指数退避重连并重新握手，
     * 直到 close() 或基座进程退出。同名重连由基座原地 rebind，槽位无需重装。
     */
    private static void serveWithReconnect(PluginRuntime plugin, String host, int port, String token,
                                           boolean tls, boolean tlsInsecure, Process base,
                                           java.util.concurrent.atomic.AtomicBoolean closing) {
        long backoffMs = 100;
        while (!closing.get() && base.isAlive()) {
            try {
                plugin.serve();
            } catch (IOException e) {
                // 连接关闭，走重连
            }
            if (closing.get() || !base.isAlive()) {
                return;
            }
            try {
                Thread.sleep(backoffMs);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return;
            }
            try {
                plugin.connect(host, port, token, 500, tls, tlsInsecure);
                backoffMs = 100;
            } catch (IOException e) {
                backoffMs = Math.min(backoffMs * 2, 5000);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return;
            }
        }
    }

    /** 健康检查。 */
    public JsonNode status() throws IOException {
        return control.status();
    }

    /** 列举基座内全部活跃运行（running/suspended）——多 Agent 寻址入口：
     *  对目标 run_id 用 team_note_write to= 发消息（自动注入其上下文）。 */
    public JsonNode listRuns() throws IOException {
        return control.listRuns();
    }

    /** 取消一个活跃运行（协作式：下一步边界生效）。 */
    public boolean cancel(String runId) throws IOException {
        return control.cancel(runId);
    }

    /** 基座子进程的 pid，便于排查。 */
    public long basePid() {
        return base.pid();
    }

    /**
     * 让基座执行一个任务，阻塞直到完成或挂起。同一时刻只能有一个在途任务。
     * 遇到需要人工审批的工具时返回 {@link RunResult#suspended()} 为真的结果，用 {@link #resume} 继续。
     */
    public RunResult run(String input) throws IOException {
        return control.run(input, RunOptions.none());
    }

    public RunResult run(String input, RunOptions options) throws IOException {
        return control.run(input, options);
    }

    /** 批准（或拒绝）一个挂起的运行并让它继续。 */
    public RunResult resume(String resumeToken, boolean approve) throws IOException {
        return control.resume(resumeToken, approve);
    }

    /** 评测判分回调：criteria 为 expect 里 judge: 后的标准，answer 为被评答案。 */
    public interface EvalJudge {
        boolean judge(String criteria, String answer);
    }

    /** 规则判分结果：pass + how（how 与 Python/TS 对齐——匹配到的前缀名，缺省 "contains"）。 */
    private record Verdict(boolean pass, String how) {}

    /** 单个评测任务的规则判分（与内核 evaluator 前缀规则同语义）。how 按**实际匹配**的前缀报告——
     *  未知前缀（如 "foo:bar"）不匹配任何规则前缀，落到缺省 contains，报 "contains" 而非伪前缀 "foo"。 */
    private static Verdict verify(String expect, String answer) {
        String a = answer.trim();
        for (String[] p : new String[][]{
                {"exact:", "exact"}, {"starts:", "starts"}, {"ends:", "ends"}, {"contains:", "contains"}}) {
            if (expect.startsWith(p[0])) {
                String needle = expect.substring(p[0].length());
                boolean pass = switch (p[1]) {
                    // 与内核/Python/TS 同语义：只忽略**实际输出**的首尾空白，
                    // 期望值按字面比较（needle 不 trim）。
                    case "exact" -> a.equals(needle);
                    case "starts" -> a.startsWith(needle);
                    case "ends" -> a.endsWith(needle);
                    default -> a.contains(needle);
                };
                return new Verdict(pass, p[1]);
            }
        }
        return new Verdict(a.contains(expect), "contains");
    }

    /** 单次运行的判分与元信息（runs 数组的元素）。 */
    record RunOutcome(boolean pass, int steps, String status, String how) {}

    /** 单任务 k 次运行判分（同时产出 runs 明细）。 */
    private static java.util.List<RunOutcome> runTask(RunFn runFn, String input, String expect,
                                                      String profile, int k, EvalJudge judge) throws IOException {
        java.util.List<RunOutcome> outcomes = new java.util.ArrayList<>();
        for (int i = 0; i < k; i++) {
            RunResult rr = runFn.run(input, profile);
            String answer = rr.answer() == null ? "" : rr.answer();
            Verdict v;
            if (expect.startsWith("judge:")) {
                // judge 回调缺失 → 该次判失败（与 Python/TS 语义一致），不抛异常
                if (judge == null) {
                    v = new Verdict(false, "judge requested but no judge callable provided");
                } else {
                    // judge 抛异常 → 只挂当次运行（与 Python/TS 一致），不中断整个评测批次
                    try {
                        v = new Verdict(judge.judge(expect.substring("judge:".length()).trim(), answer), "judge");
                    } catch (Exception e) {
                        v = new Verdict(false, "judge error: " + e);
                    }
                }
            } else {
                v = verify(expect, answer);
            }
            outcomes.add(new RunOutcome(v.pass(), rr.steps(), rr.status(), v.how()));
        }
        return outcomes;
    }

    /**
     * 入口侧批量评测：对每个任务跑 k 次，按 expect 判分并聚合 Pass@k / Pass^k。
     *
     * @param tasks 每项含 name?/input/expect/profile?（Map 形式，字段同内核任务集）
     * @param k     每任务采样次数
     * @param judge judge: 前缀的判分回调；无 judge 任务时可传 null
     * @return {"summary": {...}, "tasks": [...]}（JsonNode）
     */
    public JsonNode evaluate(java.util.List<java.util.Map<String, Object>> tasks,
                             int k, EvalJudge judge) throws IOException {
        return evaluate(tasks, k, judge, null);
    }

    /**
     * 同上，另带默认 profile：任务未声明（或空串，三语言一致的约定）profile 时
     * 用它——与 Python/TS 的 evaluate(tasks, k, judge, profile) 对齐，
     * "评的是目标 agent"的前提。
     *
     * <p>注意：内部只调用 run()，不会自动 resume；任务集中含审批任务时，需在
     * run 外层自动批准（例如覆写 run 后走完挂起），否则 suspended 的 run 会以空
     * answer 参与判分。参见 docs/operations/real-model-validation.md。
     */
    public JsonNode evaluate(java.util.List<java.util.Map<String, Object>> tasks,
                             int k, EvalJudge judge, String profile) throws IOException {
        return evaluateWith(
                (input, taskProfile) -> run(input, new RunOptions(taskProfile, null, null)),
                tasks, k, judge, profile);
    }

    /** 运行函数注入点：测试用桩替换真实 run（编排逻辑本身不依赖基座）。 */
    @FunctionalInterface
    interface RunFn {
        RunResult run(String input, String profile) throws IOException;
    }

    static JsonNode evaluateWith(RunFn runFn, java.util.List<java.util.Map<String, Object>> tasks,
                                 int k, EvalJudge judge) throws IOException {
        return evaluateWith(runFn, tasks, k, judge, null);
    }

    static JsonNode evaluateWith(RunFn runFn, java.util.List<java.util.Map<String, Object>> tasks,
                                 int k, EvalJudge judge, String defaultProfile) throws IOException {
        if (k < 1) {
            throw new IllegalArgumentException("k must be >= 1");
        }
        ObjectNode summary = Json.MAPPER.createObjectNode();
        com.fasterxml.jackson.databind.node.ArrayNode taskArr = Json.MAPPER.createArrayNode();
        int anyPass = 0;
        int allPass = 0;
        int totalRuns = 0;
        for (java.util.Map<String, Object> t : tasks) {
            String name = String.valueOf(t.getOrDefault("name", ""));
            String input = String.valueOf(t.getOrDefault("input", ""));
            String expect = String.valueOf(t.getOrDefault("expect", ""));
            // 空串视同未设置（与 Python 的 `or`、TS 的 `||` 对齐），回退调用方默认
            Object taskProfile = t.get("profile");
            String profile = (taskProfile == null || String.valueOf(taskProfile).isEmpty())
                    ? defaultProfile : String.valueOf(taskProfile);
            var outcomes = runTask(runFn, input, expect, profile, k, judge);
            boolean pak = outcomes.stream().anyMatch(RunOutcome::pass);
            boolean phk = outcomes.stream().allMatch(RunOutcome::pass);
            anyPass += pak ? 1 : 0;
            allPass += phk ? 1 : 0;
            totalRuns += k;
            ObjectNode node = taskArr.addObject();
            node.put("name", name).put("input", input).put("expect", expect);
            var runsArr = node.putArray("runs");
            for (var o : outcomes) {
                runsArr.addObject().put("pass", o.pass()).put("steps", o.steps())
                        .put("status", o.status()).put("how", o.how());
            }
            node.put("pass_at_k", pak ? 1.0 : 0.0).put("pass_hat_k", phk ? 1.0 : 0.0);
        }
        double n = tasks.isEmpty() ? 1.0 : tasks.size();
        summary.put("tasks", tasks.size()).put("runs", totalRuns)
                .put("pass_at_k", anyPass / n).put("pass_hat_k", allPass / n);
        ObjectNode out = Json.MAPPER.createObjectNode();
        out.set("summary", summary);
        out.set("tasks", taskArr);
        return out;
    }

    /** 会话草稿区：外循环的编排状态放在这里，由基座一起做检查点。 */
    public void scratchPut(String sessionId, String namespace, JsonNode value) throws IOException {
        control.scratchPut(sessionId, namespace, value);
    }

    public JsonNode scratchGet(String sessionId, String namespace) throws IOException {
        return control.scratchGet(sessionId, namespace);
    }

    public List<String> toolNames() {
        return plugin == null ? List.of() : List.copyOf(plugin.toolSpecs().keySet());
    }

    @Override
    public void close() {
        if (closed) return;
        closed = true;
        closing.set(true);
        control.shutdown();
        control.close();
        if (plugin != null) plugin.close();
        try {
            base.getOutputStream().close();
        } catch (IOException ignored) {
            // 管道可能已关闭
        }
        try {
            if (!base.waitFor(3, TimeUnit.SECONDS)) {
                base.destroyForcibly();
                base.waitFor(2, TimeUnit.SECONDS);
            }
        } catch (InterruptedException e) {
            base.destroyForcibly();
            Thread.currentThread().interrupt();
        }
    }
}
