package com.agentkit.sdk.adapters;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.ContentPart;
import com.agentkit.sdk.model.LlmRequest;
import com.agentkit.sdk.model.LlmResponse;
import com.agentkit.sdk.model.Message;
import com.agentkit.sdk.model.ModelParams;
import com.agentkit.sdk.model.ResponseFormat;
import com.agentkit.sdk.model.Role;
import com.agentkit.sdk.model.ToolCall;
import com.agentkit.sdk.model.ToolCallDelta;
import com.agentkit.sdk.model.ToolSpec;
import com.agentkit.sdk.model.Usage;
import com.agentkit.sdk.spi.DeltaEmitter;
import com.agentkit.sdk.spi.LlmProvider;
import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * OpenAI 兼容的模型层适配器（java.net.http.HttpClient，无外部依赖）。
 *
 * <p>支持 OpenAI / Azure / Ollama / vLLM 等所有兼容
 * POST /v1/chat/completions 端点的服务。流式（SSE）、工具调用、自动重试。
 *
 * <pre>{@code
 * LlmProvider llm = new OpenAIAdapter("http://localhost:11434/v1", null, "llama3");
 * PluginRuntime plugin = PluginRuntime.builder("my-app").llm(llm).build();
 * }</pre>
 */
public final class OpenAIAdapter implements LlmProvider {

    private final String baseUrl;
    private final String apiKey;
    private final String model;
    private final int maxRetries;
    private final long retryBackoffMs;
    private final Duration timeout;
    private final HttpClient client;

    private final AtomicInteger totalTokens = new AtomicInteger();
    private final AtomicInteger callCount = new AtomicInteger();

    public OpenAIAdapter(String baseUrl, String apiKey, String model) {
        this(baseUrl, apiKey, model, 3, 1000, Duration.ofSeconds(120));
    }

    public OpenAIAdapter(String baseUrl, String apiKey, String model,
                         int maxRetries, long retryBackoffMs, Duration timeout) {
        this.baseUrl = baseUrl == null ? "https://api.openai.com/v1" : baseUrl.replaceAll("/$", "");
        this.apiKey = apiKey != null ? apiKey
                : System.getenv().getOrDefault("OPENAI_API_KEY", "");
        this.model = model != null ? model : "gpt-4o-mini";
        this.maxRetries = maxRetries;
        this.retryBackoffMs = retryBackoffMs;
        this.timeout = timeout;
        this.client = HttpClient.newBuilder().connectTimeout(Duration.ofSeconds(10)).build();
    }

    @Override
    public String name() {
        return "openai:" + model;
    }

    @Override
    public boolean streaming() {
        return true;
    }

    // ---- 参数 / 结构化输出映射 ----

    private static void applyParams(ObjectNode payload, ModelParams params) {
        if (params == null) return;
        if (params.temperature() != null) payload.put("temperature", params.temperature());
        if (params.topP() != null) payload.put("top_p", params.topP());
        if (params.maxTokens() != null) payload.put("max_tokens", params.maxTokens());
        if (params.stop() != null && !params.stop().isEmpty()) {
            ArrayNode stop = payload.putArray("stop");
            params.stop().forEach(stop::add);
        }
        if (params.toolChoice() != null) {
            String choice = params.toolChoice();
            if (choice.equals("auto") || choice.equals("none") || choice.equals("required")) {
                payload.put("tool_choice", choice);
            } else {
                payload.putObject("tool_choice").put("type", "function")
                        .putObject("function").put("name", choice);
            }
        }
        if (params.reasoningEffort() != null) payload.put("reasoning_effort", params.reasoningEffort());
        if (params.parallelToolCalls() != null) payload.put("parallel_tool_calls", params.parallelToolCalls());
    }

    private static void applyResponseFormat(ObjectNode payload, ResponseFormat format) {
        if (format == null) return;
        ObjectNode schema = payload.putObject("response_format").put("type", "json_schema")
                .putObject("json_schema");
        schema.put("name", format.name() == null ? "output" : format.name());
        schema.set("schema", format.schema() == null
                ? com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode() : format.schema());
        schema.put("strict", format.strict());
    }

    private static Usage parseUsage(JsonNode usage) {
        if (usage == null || !usage.isObject()) return null;
        return new Usage(
                usage.path("prompt_tokens").asLong(0),
                usage.path("completion_tokens").asLong(0),
                usage.path("total_tokens").asLong(0),
                usage.path("prompt_tokens_details").path("cached_tokens").asLong(0));
    }

    private static JsonNode parseStructured(String content, ResponseFormat format) {
        if (format == null || content == null || content.isEmpty()) return null;
        try {
            return com.agentkit.sdk.protocol.Json.MAPPER.readTree(content);
        } catch (Exception e) {
            return null;
        }
    }

    // ---- 消息格式转换 ----

    private JsonNode openAIContent(Message m) {
        if (m.parts() == null || m.parts().isEmpty()) {
            return com.agentkit.sdk.protocol.Json.MAPPER.getNodeFactory().textNode(m.content());
        }
        ArrayNode blocks = com.agentkit.sdk.protocol.Json.MAPPER.createArrayNode();
        for (ContentPart p : m.parts()) {
            switch (p.type()) {
                case "text" -> blocks.addObject().put("type", "text").put("text", p.text());
                case "image" -> blocks.addObject().put("type", "image_url")
                        .putObject("image_url")
                        .put("url", "data:" + (p.mime() == null ? "image/png" : p.mime())
                                + ";base64," + (p.data() == null ? "" : p.data()))
                        .put("detail", p.detail() == null ? "auto" : p.detail());
                case "document" -> blocks.addObject().put("type", "text")
                        .put("text", "[document " + (p.name() == null ? p.mime() : p.name()) + "]");
                case "audio" -> blocks.addObject().put("type", "text")
                        .put("text", "[audio " + p.mime() + "]");
                default -> { }
            }
        }
        return blocks.isEmpty()
                ? com.agentkit.sdk.protocol.Json.MAPPER.getNodeFactory().textNode(m.content())
                : blocks;
    }

    private ArrayNode toOpenAIMessages(List<Message> messages, String statusBar) {
        var arr = com.agentkit.sdk.protocol.Json.MAPPER.createArrayNode();
        for (Message m : messages) {
            ObjectNode obj = arr.addObject();
            switch (m.role()) {
                case SYSTEM -> obj.put("role", "system").put("content", m.content());
                case USER -> obj.put("role", "user").set("content", openAIContent(m));
                case ASSISTANT -> {
                    obj.put("role", "assistant");
                    if (m.content() != null && !m.content().isEmpty()) obj.set("content", openAIContent(m));
                    StringBuilder reasoning = new StringBuilder();
                    for (ContentPart p : m.parts() == null ? List.<ContentPart>of() : m.parts()) {
                        if ("reasoning".equals(p.type()) && p.text() != null) reasoning.append(p.text());
                    }
                    if (reasoning.length() > 0) obj.put("reasoning_content", reasoning.toString());
                    if (m.toolCalls() != null && !m.toolCalls().isEmpty()) {
                        ArrayNode tcs = obj.putArray("tool_calls");
                        for (ToolCall tc : m.toolCalls()) {
                            ObjectNode tcNode = tcs.addObject();
                            tcNode.put("id", tc.id()).put("type", "function");
                            tcNode.putObject("function")
                                    .put("name", tc.name())
                                    .put("arguments", tc.arguments() == null ? "{}" : tc.arguments().toString());
                        }
                    }
                }
                case TOOL -> obj.put("role", "tool").put("tool_call_id",
                        m.toolCallId() == null ? "" : m.toolCallId()).put("content", m.content());
            }
        }
        // 状态栏放 system 末尾：稳定前缀 + 动态后缀，不破坏 messages 的增量前缀。
        if (statusBar != null && !statusBar.isBlank()) {
            boolean attached = false;
            for (JsonNode node : arr) {
                if ("system".equals(node.path("role").asText())) {
                    ((ObjectNode) node).put("content",
                            node.path("content").asText("") + "\n\n" + statusBar);
                    attached = true;
                    break;
                }
            }
            if (!attached) {
                arr.insert(0, com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode()
                        .put("role", "system").put("content", statusBar));
            }
        }
        return arr;
    }

    private ArrayNode toOpenAITools(List<ToolSpec> tools) {
        var arr = com.agentkit.sdk.protocol.Json.MAPPER.createArrayNode();
        for (ToolSpec t : tools) {
            arr.addObject().put("type", "function")
                    .putObject("function")
                    .put("name", t.name())
                    .put("description", t.description() == null ? "" : t.description())
                    .set("parameters", t.parameters() != null ? (JsonNode) t.parameters()
                            : com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode());
        }
        return arr;
    }

    // ---- HTTP 调用（带重试） ----

    private JsonNode post(ObjectNode payload) throws Exception {
        HttpRequest.Builder req = HttpRequest.newBuilder()
                .uri(URI.create(baseUrl + "/chat/completions"))
                .timeout(timeout)
                .header("Content-Type", "application/json")
                .header("Authorization", "Bearer " + apiKey)
                .POST(HttpRequest.BodyPublishers.ofString(payload.toString()));

        Exception lastErr = null;
        for (int attempt = 0; attempt <= maxRetries; attempt++) {
            try {
                HttpResponse<String> resp = client.send(req.build(), HttpResponse.BodyHandlers.ofString());
                if (resp.statusCode() >= 400) {
                    throw new RuntimeException("HTTP " + resp.statusCode() + ": " + resp.body());
                }
                return com.agentkit.sdk.protocol.Json.MAPPER.readTree(resp.body());
            } catch (Exception e) {
                lastErr = e;
                if (attempt < maxRetries) {
                    long delay = retryBackoffMs * (1L << attempt);
                    System.err.printf("[openai] attempt %d failed (%s), retrying in %dms%n", attempt + 1, e.getMessage(), delay);
                    Thread.sleep(delay);
                }
            }
        }
        throw new RuntimeException("OpenAI adapter failed after " + (maxRetries + 1) + " attempts: " + lastErr);
    }

    private record StreamResult(String text, int totalTokens, Usage usage, String finishReason,
                                List<ToolCall> toolCalls, List<ContentPart> parts) {}

    private StreamResult postStream(ObjectNode payload, DeltaEmitter deltas, CallContext ctx) throws Exception {
        payload.put("stream", true);
        // 让兼容端点把 usage 放进末尾 chunk（OpenAI 默认不返回）。
        payload.putObject("stream_options").put("include_usage", true);
        HttpRequest req = HttpRequest.newBuilder()
                .uri(URI.create(baseUrl + "/chat/completions"))
                .timeout(timeout)
                .header("Content-Type", "application/json")
                .header("Authorization", "Bearer " + apiKey)
                .POST(HttpRequest.BodyPublishers.ofString(payload.toString()))
                .build();

        HttpResponse<java.io.InputStream> resp = client.send(req, HttpResponse.BodyHandlers.ofInputStream());
        if (resp.statusCode() >= 400) {
            throw new RuntimeException("HTTP " + resp.statusCode());
        }

        StringBuilder text = new StringBuilder();
        StringBuilder reasoning = new StringBuilder();
        java.util.TreeMap<Integer, String[]> toolAcc = new java.util.TreeMap<>();
        int used = 0;
        Usage usage = null;
        String finishReason = null;
        try (BufferedReader reader = new BufferedReader(new InputStreamReader(resp.body()))) {
            String line;
            while ((line = reader.readLine()) != null) {
                if (ctx.cancelled()) break;
                if (!line.startsWith("data: ")) continue;
                String data = line.substring(6);
                if ("[DONE]".equals(data)) break;
                try {
                    JsonNode chunk = com.agentkit.sdk.protocol.Json.MAPPER.readTree(data);
                    if (chunk.hasNonNull("usage")) {
                        usage = parseUsage(chunk.path("usage"));
                        if (usage != null) used = (int) usage.totalTokens();
                    }
                    JsonNode finish = chunk.path("choices").path(0).path("finish_reason");
                    if (finish.isTextual()) finishReason = finish.asText();
                    JsonNode deltaNode = chunk.path("choices").path(0).path("delta");
                    JsonNode delta = deltaNode.path("content");
                    if (delta.isTextual()) {
                        String piece = delta.asText();
                        text.append(piece);
                        deltas.text(piece);
                    }
                    JsonNode r = deltaNode.hasNonNull("reasoning_content")
                            ? deltaNode.path("reasoning_content") : deltaNode.path("reasoning");
                    if (r.isTextual() && !r.asText().isEmpty()) {
                        reasoning.append(r.asText());
                        deltas.reasoning(r.asText());
                    }
                    for (JsonNode tc : deltaNode.path("tool_calls")) {
                        int idx = tc.path("index").asInt(0);
                        String[] acc = toolAcc.computeIfAbsent(idx, k -> new String[]{"", "", ""});
                        String id = tc.path("id").asText("");
                        String name = tc.path("function").path("name").asText("");
                        String arg = tc.path("function").path("arguments").asText("");
                        if (!id.isEmpty()) acc[0] = id;
                        if (!name.isEmpty()) acc[1] = name;
                        if (!arg.isEmpty()) acc[2] += arg;
                        if (!id.isEmpty() || !name.isEmpty() || !arg.isEmpty()) {
                            deltas.toolCall(new ToolCallDelta(idx,
                                    id.isEmpty() ? null : id,
                                    name.isEmpty() ? null : name, arg));
                        }
                    }
                } catch (Exception ignored) {
                }
            }
        }
        List<ToolCall> calls = new ArrayList<>();
        for (String[] acc : toolAcc.values()) {
            JsonNode args;
            try {
                args = com.agentkit.sdk.protocol.Json.MAPPER.readTree(acc[2].isEmpty() ? "{}" : acc[2]);
            } catch (Exception e) {
                args = com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode();
            }
            calls.add(new ToolCall(acc[0], acc[1], args));
        }
        List<ContentPart> parts = new ArrayList<>();
        if (reasoning.length() > 0) parts.add(ContentPart.reasoning(reasoning.toString(), null));
        if (text.length() > 0) parts.add(ContentPart.text(text.toString()));
        return new StreamResult(text.toString(), used, usage, finishReason, calls, parts);
    }

    // ---- LlmProvider 接口 ----

    @Override
    public LlmResponse complete(CallContext ctx, LlmRequest request) throws Exception {
        var payload = com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode();
        payload.put("model", model);
        payload.set("messages", toOpenAIMessages(request.messages(), request.statusBar()));
        if (request.tools() != null && !request.tools().isEmpty()) {
            payload.set("tools", toOpenAITools(request.tools()));
        }
        applyParams(payload, request.params());
        applyResponseFormat(payload, request.responseFormat());

        JsonNode body = post(payload);
        JsonNode choice = body.path("choices").path(0).path("message");
        String content = choice.path("content").asText("");
        if (choice.path("content").isArray()) {
            StringBuilder text = new StringBuilder();
            for (JsonNode part : choice.path("content")) {
                if ("text".equals(part.path("type").asText())) text.append(part.path("text").asText(""));
            }
            content = text.toString();
        }

        List<ToolCall> toolCalls = new ArrayList<>();
        for (JsonNode tc : choice.path("tool_calls")) {
            String args = tc.path("function").path("arguments").asText("{}");
            JsonNode parsedArgs;
            try {
                parsedArgs = com.agentkit.sdk.protocol.Json.MAPPER.readTree(args);
            } catch (Exception e) {
                parsedArgs = com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode();
            }
            toolCalls.add(new ToolCall(
                    tc.path("id").asText(""),
                    tc.path("function").path("name").asText(""),
                    parsedArgs));
        }

        // Token 追踪；同时回传给引擎（LlmUsage 事件/成本预算依赖它）
        Usage usage = parseUsage(body.path("usage"));
        int used = usage == null ? 0 : (int) usage.totalTokens();
        totalTokens.addAndGet(used);
        callCount.incrementAndGet();
        String finishReason = body.path("choices").path(0).path("finish_reason").asText(null);

        String reasoning = choice.path("reasoning_content").asText(choice.path("reasoning").asText(""));
        List<ContentPart> parts = new ArrayList<>();
        if (!reasoning.isEmpty()) parts.add(ContentPart.reasoning(reasoning, null));
        if (!content.isEmpty()) parts.add(ContentPart.text(content));
        Message msg = new Message(Role.ASSISTANT, content, toolCalls, null, parts);
        return new LlmResponse(msg, used, usage, finishReason,
                parseStructured(content, request.responseFormat()));
    }

    public LlmResponse completeStream(CallContext ctx, LlmRequest request, DeltaEmitter deltas) throws Exception {
        var payload = com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode();
        payload.put("model", model);
        payload.set("messages", toOpenAIMessages(request.messages(), request.statusBar()));
        if (request.tools() != null && !request.tools().isEmpty()) {
            payload.set("tools", toOpenAITools(request.tools()));
        }
        applyParams(payload, request.params());
        applyResponseFormat(payload, request.responseFormat());

        StreamResult streamed = postStream(payload, deltas, ctx);
        totalTokens.addAndGet(streamed.totalTokens());
        callCount.incrementAndGet();
        Message msg = new Message(Role.ASSISTANT, streamed.text(), streamed.toolCalls(), null, streamed.parts());
        return new LlmResponse(msg, streamed.totalTokens(),
                streamed.usage(), streamed.finishReason(),
                parseStructured(streamed.text(), request.responseFormat()));
    }

    public int totalTokens() { return totalTokens.get(); }
    public int callCount() { return callCount.get(); }
}
