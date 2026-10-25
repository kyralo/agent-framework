package com.agentkit.sdk.adapters;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.LlmRequest;
import com.agentkit.sdk.model.LlmResponse;
import com.agentkit.sdk.model.Message;
import com.agentkit.sdk.model.Role;
import com.agentkit.sdk.model.ToolCall;
import com.agentkit.sdk.model.ToolSpec;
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

    // ---- 消息格式转换 ----

    private ArrayNode toOpenAIMessages(List<Message> messages) {
        var arr = com.agentkit.sdk.protocol.Json.MAPPER.createArrayNode();
        for (Message m : messages) {
            ObjectNode obj = arr.addObject();
            switch (m.role()) {
                case SYSTEM -> obj.put("role", "system").put("content", m.content());
                case USER -> obj.put("role", "user").put("content", m.content());
                case ASSISTANT -> {
                    obj.put("role", "assistant");
                    if (m.content() != null && !m.content().isEmpty()) obj.put("content", m.content());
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

    private String postStream(ObjectNode payload, DeltaEmitter deltas, CallContext ctx) throws Exception {
        payload.put("stream", true);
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
        try (BufferedReader reader = new BufferedReader(new InputStreamReader(resp.body()))) {
            String line;
            while ((line = reader.readLine()) != null) {
                if (ctx.cancelled()) break;
                if (!line.startsWith("data: ")) continue;
                String data = line.substring(6);
                if ("[DONE]".equals(data)) break;
                try {
                    JsonNode chunk = com.agentkit.sdk.protocol.Json.MAPPER.readTree(data);
                    JsonNode delta = chunk.path("choices").path(0).path("delta").path("content");
                    if (delta.isTextual()) {
                        String piece = delta.asText();
                        text.append(piece);
                        deltas.text(piece);
                    }
                } catch (Exception ignored) {
                }
            }
        }
        return text.toString();
    }

    // ---- LlmProvider 接口 ----

    @Override
    public LlmResponse complete(CallContext ctx, LlmRequest request) throws Exception {
        var payload = com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode();
        payload.put("model", model);
        payload.set("messages", toOpenAIMessages(request.messages()));
        if (request.tools() != null && !request.tools().isEmpty()) {
            payload.set("tools", toOpenAITools(request.tools()));
        }

        JsonNode body = post(payload);
        JsonNode choice = body.path("choices").path(0).path("message");
        String content = choice.path("content").asText("");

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

        // Token 追踪
        totalTokens.addAndGet(body.path("usage").path("total_tokens").asInt(0));
        callCount.incrementAndGet();

        Message msg = toolCalls.isEmpty()
                ? Message.assistant(content)
                : Message.assistantToolCalls(toolCalls);
        return new LlmResponse(msg);
    }

    public LlmResponse completeStream(CallContext ctx, LlmRequest request, DeltaEmitter deltas) throws Exception {
        var payload = com.agentkit.sdk.protocol.Json.MAPPER.createObjectNode();
        payload.put("model", model);
        payload.set("messages", toOpenAIMessages(request.messages()));
        if (request.tools() != null && !request.tools().isEmpty()) {
            payload.set("tools", toOpenAITools(request.tools()));
        }

        String text = postStream(payload, deltas, ctx);
        callCount.incrementAndGet();
        return new LlmResponse(Message.assistant(text));
    }

    public int totalTokens() { return totalTokens.get(); }
    public int callCount() { return callCount.get(); }
}
