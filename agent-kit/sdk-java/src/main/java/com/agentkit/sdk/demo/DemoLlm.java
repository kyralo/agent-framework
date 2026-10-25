package com.agentkit.sdk.demo;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.LlmRequest;
import com.agentkit.sdk.model.LlmResponse;
import com.agentkit.sdk.model.Message;
import com.agentkit.sdk.model.Role;
import com.agentkit.sdk.model.ToolCall;
import com.agentkit.sdk.protocol.Json;
import com.agentkit.sdk.spi.DeltaEmitter;
import com.agentkit.sdk.spi.LlmProvider;
import com.fasterxml.jackson.databind.JsonNode;
import java.util.List;

/**
 * 演示用的"模型"：不调用任何真实模型，行为确定。
 *
 * <ul>
 *   <li>{@code greet X} -> 调 Java 实现的工具 greet</li>
 *   <li>{@code save X} -> 调写类工具 save_note（需要人工审批，运行会挂起）</li>
 *   <li>{@code delegate X} -> 用 worker profile 起一个子运行</li>
 *   <li>工具返回后复述结果；其他输入回显</li>
 * </ul>
 *
 * <p>声明了流式能力：最终文本按 8 字符一段经 {@link DeltaEmitter} 增量发出，演示 llm.delta。
 */
public final class DemoLlm implements LlmProvider {
    @Override
    public String name() {
        return "java-demo-llm";
    }

    @Override
    public boolean streaming() {
        return true;
    }

    @Override
    public LlmResponse complete(CallContext ctx, LlmRequest request) {
        List<Message> msgs = request.messages();
        Message last = msgs.stream().filter(m -> m.role() != Role.SYSTEM).reduce((a, b) -> b).orElse(msgs.get(msgs.size() - 1));

        if (last.role() == Role.TOOL) {
            return new LlmResponse(Message.assistant("[java-llm] tool said: " + last.content()));
        }
        String text = last.content();
        if (text.startsWith("greet ")) {
            return toolCall("greet", Json.MAPPER.createObjectNode().put("name", text.substring(6)));
        }
        if (text.startsWith("save ")) {
            return toolCall("save_note", Json.MAPPER.createObjectNode().put("text", text.substring(5)));
        }
        if (text.startsWith("delegate ")) {
            // 子运行：用清单里的 worker profile，独立上下文，只拿回最终答案
            return toolCall("delegate", Json.MAPPER.createObjectNode().put("profile", "worker").put("input", text.substring(9)));
        }
        return new LlmResponse(Message.assistant("[java-llm] echo: " + last.content()));
    }

    @Override
    public LlmResponse complete(CallContext ctx, LlmRequest request, DeltaEmitter deltas) throws Exception {
        LlmResponse resp = complete(ctx, request);
        // 与真实模型一致：边生成边发增量，最后返回完整消息。
        String text = resp.message().content();
        for (int i = 0; i < text.length(); i += 8) {
            if (ctx.cancelled()) {
                break; // 内核已取消这次调用，不再生成
            }
            deltas.text(text.substring(i, Math.min(text.length(), i + 8)));
        }
        return resp;
    }

    private static LlmResponse toolCall(String name, JsonNode args) {
        return new LlmResponse(Message.assistantToolCalls(List.of(new ToolCall("java-call-1", name, args))));
    }
}
