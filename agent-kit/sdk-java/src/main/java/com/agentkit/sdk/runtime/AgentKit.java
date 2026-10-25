package com.agentkit.sdk.runtime;

import com.fasterxml.jackson.databind.JsonNode;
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
    private volatile boolean closed;

    private AgentKit(Process base, PluginRuntime plugin, ControlClient control) {
        this.base = base;
        this.plugin = plugin;
        this.control = control;
    }

    public static Builder builder() {
        return new Builder();
    }

    public static final class Builder {
        private Path manifest;
        private Path baseBinary;
        private PluginRuntime plugin;
        private Duration startupTimeout = Duration.ofSeconds(15);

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

                if (plugin != null) {
                    plugin.connect(host, port, token, 5_000);
                    Thread serveThread = new Thread(() -> serveQuietly(plugin), "agentkit-plugin");
                    serveThread.setDaemon(true);
                    serveThread.start();
                }
                ControlClient control = ControlClient.connect(host, port, token);
                return new AgentKit(proc, plugin, control);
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

    private static void serveQuietly(PluginRuntime plugin) {
        try {
            plugin.serve();
        } catch (IOException e) {
            // 基座退出或连接关闭时读循环会结束，属于正常收尾
        }
    }

    /** 健康检查。 */
    public JsonNode status() throws IOException {
        return control.status();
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
