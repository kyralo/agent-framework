package com.agentkit.sdk.demo;

import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.runtime.AgentKit;
import com.agentkit.sdk.runtime.PluginRuntime;
import com.agentkit.sdk.runtime.RunOptions;
import com.agentkit.sdk.runtime.RunResult;
import com.fasterxml.jackson.databind.JsonNode;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;

/**
 * 演示应用入口：Java 拉起 Rust 基座，用 Java 实现替换模型层并新增工具，然后依次执行命令行里的任务。
 *
 * <pre>
 * java -Dagentkit.base=core/target/debug/agent-kit -Dagentkit.manifest=manifest.json \
 *      -cp ... com.agentkit.sdk.demo.DemoApp "greet Alice" "save hello" "delegate hi"
 * </pre>
 *
 * <ul>
 *   <li>遇到需要审批的工具时，应用自己决定批准还是拒绝：默认批准，加 {@code --deny} 则拒绝</li>
 *   <li>{@code --same-session}：所有任务放进第一个任务的会话，并演示会话草稿区</li>
 *   <li>{@code --hold}：执行完后挂住，用于验证 Java 被强杀时基座会自行退出</li>
 * </ul>
 */
public final class DemoApp {
    public static void main(String[] args) throws Exception {
        List<String> prompts = new ArrayList<>();
        boolean hold = false;
        boolean deny = false;
        boolean sameSession = false;
        for (String a : args) {
            switch (a) {
                case "--hold" -> hold = true;
                case "--deny" -> deny = true;
                case "--same-session" -> sameSession = true;
                default -> prompts.add(a);
            }
        }

        Path manifest = Path.of(System.getProperty("agentkit.manifest", "manifest.json"));
        PluginRuntime plugin = PluginRuntime.builder("java-demo")
                .version("0.1.0")
                .llm(new DemoLlm())
                .tool(new GreetTool())
                .tool(new NoteTool())
                .build();

        try (AgentKit kit = AgentKit.builder().manifest(manifest).plugin(plugin).start()) {
            System.out.println("BASE_PID=" + kit.basePid());
            Set<String> sessions = new LinkedHashSet<>();
            String session = null;
            for (String prompt : prompts) {
                RunOptions options = sameSession && session != null ? RunOptions.inSession(session) : RunOptions.none();
                RunResult r = kit.run(prompt, options);
                while (r.suspended()) {
                    System.out.println("SUSPENDED: " + r.suspendedReason());
                    r = kit.resume(r.resumeToken(), !deny);
                }
                sessions.add(r.sessionId());
                session = r.sessionId();
                long children = countChildRuns(r.events());
                if (children > 0) System.out.println("CHILD_RUNS=" + children);
                System.out.println(r.answer());
            }
            if (sameSession && session != null) {
                // 外循环的编排状态放在会话草稿区，由基座一起持有
                kit.scratchPut(session, "demo", Json.MAPPER.createObjectNode().put("tasks_done", prompts.size()));
                System.out.println("SESSIONS=" + sessions.size());
                System.out.println("SCRATCH=" + kit.scratchGet(session, "demo"));
            }
            if (hold) {
                System.out.println("HOLDING");
                System.out.flush();
                Thread.sleep(60_000);
            }
        }
    }

    private static long countChildRuns(JsonNode events) {
        long n = 0;
        for (JsonNode e : events) {
            if ("run_started".equals(e.path("type").asText()) && e.path("parent_run_id").isTextual()) n++;
        }
        return n;
    }
}
