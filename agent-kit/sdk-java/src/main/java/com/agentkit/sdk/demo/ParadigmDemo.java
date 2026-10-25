package com.agentkit.sdk.demo;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.LlmRequest;
import com.agentkit.sdk.model.LlmResponse;
import com.agentkit.sdk.model.Message;
import com.agentkit.sdk.model.Role;
import com.agentkit.sdk.model.SideEffect;
import com.agentkit.sdk.model.ToolCall;
import com.agentkit.sdk.model.ToolResult;
import com.agentkit.sdk.model.ToolSpec;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.spi.LlmProvider;
import com.agentkit.sdk.spi.Tool;
import com.fasterxml.jackson.databind.JsonNode;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * 四范式流水线演示：Planning → Tool Use → Multi-agent → Reflection。
 * 一条 LLM 按消息内容路由三种角色（writer / checker / critic），不是并列调用。
 */
public final class ParadigmDemo {

    public static final class ParadigmLlm implements LlmProvider {
        private final AtomicInteger writerCalls = new AtomicInteger();

        @Override
        public String name() { return "paradigm-llm"; }

        @Override
        public LlmResponse complete(CallContext ctx, LlmRequest request) {
            List<Message> msgs = request.messages();
            String all = msgs.stream().map(Message::content)
                    .reduce("", (a, b) -> a + " " + b);
            Message last = msgs.get(msgs.size() - 1);

            // ---- critic（评审门子运行）：消息里有 review-gate 格式化文本 ----
            if (all.contains("请审查")) {
                if (all.contains("v1")) {
                    return new LlmResponse(Message.assistant("REVIEW: add error handling and retry logic"));
                }
                return new LlmResponse(Message.assistant("PASS: spec is complete"));
            }

            // ---- checker（delegate 子运行）：用户消息以 check: 开头 ----
            String lastUser = msgs.stream().filter(m -> m.role() == Role.USER)
                    .reduce((a, b) -> b).map(Message::content).orElse("");
            if (lastUser.startsWith("check:")) {
                boolean hasTool = msgs.size() >= 2 && msgs.get(msgs.size() - 2).role() == Role.TOOL;
                if (hasTool) {
                    return new LlmResponse(Message.assistant("CHECK: passed, data is consistent"));
                }
                return new LlmResponse(Message.assistantToolCalls(List.of(
                        new ToolCall("chk1", "team_note_write",
                                Json.MAPPER.createObjectNode().put("text", "checker verified: data source is reliable")))));
            }

            // ---- writer（根运行）：按步推进流水线 ----
            int step = writerCalls.incrementAndGet();
            var doneTools = msgs.stream().flatMap(m -> m.toolCalls().stream())
                    .map(ToolCall::name).toList();

            if (!doneTools.contains("todo_write")) {
                var todos = Json.MAPPER.createObjectNode();
                var arr = todos.putArray("todos");
                for (String[] item : new String[][]{{"gather requirements"}, {"delegate check"}, {"write spec"}}) {
                    arr.addObject().put("text", item[0]).put("status", "pending");
                }
                return new LlmResponse(Message.assistantToolCalls(List.of(
                        new ToolCall("plan1", "todo_write", todos))));
            }
            if (!doneTools.contains("fetch_data")) {
                return new LlmResponse(Message.assistantToolCalls(List.of(
                        new ToolCall("fetch1", "fetch_data",
                                Json.MAPPER.createObjectNode().put("topic", "api design")))));
            }
            if (!doneTools.contains("delegate")) {
                return new LlmResponse(Message.assistantToolCalls(List.of(
                        new ToolCall("del1", "delegate", Json.MAPPER.createObjectNode()
                                .put("profile", "checker").put("input", "check: api design data")))));
            }
            if (step <= 4) {
                return new LlmResponse(Message.assistant("SPEC v1: basic API design with endpoints and data models"));
            }
            return new LlmResponse(Message.assistant(
                    "SPEC v2: complete API design with error handling, retry logic, rate limiting, and monitoring"));
        }
    }

    public static final class FetchDataTool implements Tool {
        @Override
        public ToolSpec spec() {
            try {
                JsonNode schema = Json.MAPPER.readTree(
                        "{\"type\":\"object\",\"properties\":{\"topic\":{\"type\":\"string\"}},\"required\":[\"topic\"]}");
                return new ToolSpec("fetch_data", "Fetch data for a topic.", schema, SideEffect.READ, 2000);
            } catch (Exception e) { throw new IllegalStateException(e); }
        }

        @Override
        public ToolResult invoke(CallContext ctx, JsonNode arguments) {
            return ToolResult.ok("data for " + arguments.path("topic").asText("") + ": 3 endpoints, 2 models, 1 auth flow");
        }
    }
}
