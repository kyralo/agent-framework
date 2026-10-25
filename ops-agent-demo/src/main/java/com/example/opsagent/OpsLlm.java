package com.example.opsagent;

import com.agentkit.sdk.model.CallContext;
import com.agentkit.sdk.model.LlmRequest;
import com.agentkit.sdk.model.LlmResponse;
import com.agentkit.sdk.model.Message;
import com.agentkit.sdk.model.Role;
import com.agentkit.sdk.model.ToolCall;
import com.agentkit.sdk.spi.LlmProvider;
import com.fasterxml.jackson.databind.JsonNode;

import java.util.List;

/**
 * 场景:IT 运维工单 Agent。
 *
 * 一个 LlmProvider 承载全部"角色"的决策逻辑(真实产品中这由提示词+真实模型承担,
 * 这里用确定性逻辑演示引擎能力):
 *
 *   用户问"怎么做/是什么"     → retrieval_search 查运维知识库(RAG)
 *   用户问"当前告警/状态"     → query_alerts 工具(只读,直接执行)
 *   用户要"重启/清理"        → run_command 工具(写/危险 → 引擎触发审批挂起)
 *   "写入知识库: …"          → retrieval_add(演示引导:灌入运维手册)
 *   拿到工具结果             → 复述结论
 */
public final class OpsLlm implements LlmProvider {

    @Override
    public String name() {
        return "ops-llm";
    }

    @Override
    public LlmResponse complete(CallContext ctx, LlmRequest request) {
        var msgs = request.messages();
        String last = lastNonSystem(msgs);

        // 有工具结果 → 基于观察作答(模型正常行为:综合工具输出)
        if (msgs.stream().anyMatch(m -> m.role() == Role.TOOL)) {
            return text("[结论] " + summarize(last));
        }

        // 路由 0:知识库灌入(演示引导任务)
        if (last.contains("写入知识库")) {
            String doc = last.substring(last.indexOf("写入知识库") + 5).replaceFirst("^[::]\\s*", "").trim();
            return toolCall("kb-add", "retrieval_add",
                    Json.obj("content", doc, "source", "ops-manual"));
        }

        // 路由 1:状态查询 → 只读告警工具。
        // 必须排在知识问答之前:"当前有什么告警"同时含"什么"与"告警",场景词优先。
        if (last.contains("告警") || last.contains("状态") || last.contains("监控")) {
            return toolCall("al1", "query_alerts", Json.obj("scope", "all"));
        }

        // 路由 2:知识问答 → RAG 检索
        if (last.contains("怎么") || last.contains("什么") || last.contains("为何")) {
            return toolCall("kb1", "retrieval_search",
                    Json.obj("query", extractKeyword(last), "top_k", 3));
        }

        // 路由 3:危险操作 → run_command(write/dangerous,引擎触发审批)
        if (last.contains("重启") || last.contains("清理") || last.contains("执行")) {
            String cmd = last.contains("重启") ? "systemctl restart app"
                    : last.contains("清理") ? "rm -rf /tmp/app-cache/*"
                    : "echo noop";
            return toolCall("cmd1", "run_command", Json.obj("command", cmd));
        }

        // 兜底:先查知识库
        return toolCall("kb0", "retrieval_search", Json.obj("query", last, "top_k", 3));
    }

    private static String lastNonSystem(List<Message> msgs) {
        for (int i = msgs.size() - 1; i >= 0; i--) {
            if (msgs.get(i).role() != Role.SYSTEM) return msgs.get(i).content();
        }
        return "";
    }

    private static String summarize(String toolOutput) {
        return toolOutput.length() > 150 ? toolOutput.substring(0, 150) + "…" : toolOutput;
    }

    private static String extractKeyword(String text) {
        for (String kw : new String[]{"JVM", "数据库", "网络", "磁盘", "发布"}) {
            if (text.contains(kw)) return kw;
        }
        return "运维手册";
    }

    private static LlmResponse text(String content) {
        return new LlmResponse(Message.assistant(content));
    }

    private static LlmResponse toolCall(String id, String name, JsonNode args) {
        return new LlmResponse(Message.assistantToolCalls(List.of(new ToolCall(id, name, args))));
    }
}
