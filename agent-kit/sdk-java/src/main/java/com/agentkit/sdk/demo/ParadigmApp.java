package com.agentkit.sdk.demo;

import com.agentkit.sdk.runtime.AgentKit;
import com.agentkit.sdk.runtime.PluginRuntime;
import com.agentkit.sdk.runtime.RunOptions;
import com.agentkit.sdk.runtime.RunResult;
import com.fasterxml.jackson.databind.JsonNode;
import java.nio.file.Path;

/**
 * 四范式流水线入口：Planning → Tool Use → Multi-agent → Reflection。
 *
 * <pre>
 * java -Dagentkit.base=... -cp ... com.agentkit.sdk.demo.ParadigmApp --manifest manifest.paradigm-java.json
 * </pre>
 */
public final class ParadigmApp {
    public static void main(String[] args) throws Exception {
        String manifest = "manifest.paradigm-java.json";
        for (int i = 0; i < args.length - 1; i++) {
            if ("--manifest".equals(args[i])) manifest = args[i + 1];
        }

        PluginRuntime plugin = PluginRuntime.builder("java-demo")
                .version("0.1.0")
                .llm(new ParadigmDemo.ParadigmLlm())
                .tool(new ParadigmDemo.FetchDataTool())
                .build();

        try (AgentKit kit = AgentKit.builder()
                .manifest(Path.of(manifest))
                .plugin(plugin)
                .start()) {
            System.out.println("BASE_PID=" + kit.basePid());
            RunResult r = kit.run("write a spec", RunOptions.profile("writer"));
            while (r.suspended()) {
                System.out.println("SUSPENDED: " + r.suspendedReason());
                r = kit.resume(r.resumeToken(), true);
            }
            for (JsonNode e : r.events()) {
                String type = e.path("type").asText("");
                if ("todo_updated".equals(type)) {
                    System.out.printf("PIPELINE_PLAN: pending=%s in_progress=%s done=%s%n",
                            e.path("pending").asInt(), e.path("in_progress").asInt(), e.path("done").asInt());
                } else if ("run_started".equals(type) && e.path("parent_run_id").isTextual()) {
                    System.out.printf("PIPELINE_DELEGATE: child=%s profile=%s%n",
                            e.path("run_id").asText(), e.path("profile").asText());
                } else if ("review_looped".equals(type)) {
                    System.out.printf("PIPELINE_REVIEW: revision=%s passed=%s%n",
                            e.path("revision").asInt(), e.path("passed").asBoolean());
                } else if ("tool_finished".equals(type) && "team_note_write".equals(e.path("name").asText())) {
                    System.out.println("PIPELINE_TEAM_NOTE: checker shared its finding");
                }
            }
            System.out.println("ANSWER: " + r.answer());
        }
    }
}
