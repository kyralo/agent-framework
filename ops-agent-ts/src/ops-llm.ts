/** 场景"模型":一个 LlmProvider 承载全部路由决策(真实产品中由提示词+真实模型承担)。
 * 与 Java 版 OpsLlm 同语义:
 *
 *   用户问"怎么做/是什么"  → retrieval_search 查运维知识库(RAG)
 *   用户问"当前告警/状态"  → query_alerts 工具(只读,直接执行)
 *   用户要"重启/清理"     → run_command 工具(危险 → 引擎触发审批挂起)
 *   "写入知识库: …"       → retrieval_add(演示引导:灌入运维手册)
 *   拿到工具结果          → 复述结论
 */

import { assistant, assistantToolCalls, CallContext, LlmRequest, LlmResponse, Message, ToolCall } from "../../agent-kit/sdk-typescript/src/model";
import { LlmProvider } from "../../agent-kit/sdk-typescript/src/spi";

const KEYWORDS = ["JVM", "数据库", "网络", "磁盘", "发布"];

function lastNonSystem(msgs: Message[]): string {
  // 状态栏是最后一条 system 消息,跳过它取真实的最后一条
  for (let i = msgs.length - 1; i >= 0; i--) {
    if (msgs[i].role !== "system") return msgs[i].content;
  }
  return "";
}

function extractKeyword(text: string): string {
  for (const kw of KEYWORDS) {
    if (text.includes(kw)) return kw;
  }
  return "运维手册";
}

function summarize(toolOutput: string): string {
  return toolOutput.length > 150 ? toolOutput.slice(0, 150) + "…" : toolOutput;
}

export class OpsLlm implements LlmProvider {
  name(): string {
    return "ops-llm-ts";
  }

  complete(ctx: CallContext, request: LlmRequest): LlmResponse {
    const msgs = request.messages;
    const last = lastNonSystem(msgs);

    // 有工具结果 → 基于观察作答(模型正常行为:综合工具输出)
    if (msgs.some((m) => m.role === "tool")) {
      return { message: assistant("[结论] " + summarize(last)) };
    }

    // 路由 0:知识库灌入(演示引导任务)
    if (last.includes("写入知识库")) {
      const doc = last.split("写入知识库", 2)[1].replace(/^[::]\s*/, "").trim();
      return this.toolCall("kb-add", "retrieval_add", { content: doc, source: "ops-manual" });
    }

    // 路由 1:状态查询 → 只读告警工具。
    // 必须排在知识问答之前:"当前有什么告警"同时含"什么"与"告警",场景词优先。
    if (last.includes("告警") || last.includes("状态") || last.includes("监控")) {
      return this.toolCall("al1", "query_alerts", { scope: "all" });
    }

    // 路由 2:知识问答 → RAG 检索
    if (last.includes("怎么") || last.includes("什么") || last.includes("为何")) {
      return this.toolCall("kb1", "retrieval_search", { query: extractKeyword(last), top_k: 3 });
    }

    // 路由 3:危险操作 → run_command(dangerous,引擎触发审批)
    if (last.includes("重启") || last.includes("清理") || last.includes("执行")) {
      const cmd = last.includes("重启") ? "systemctl restart app"
        : last.includes("清理") ? "rm -rf /tmp/app-cache/*"
        : "echo noop";
      return this.toolCall("cmd1", "run_command", { command: cmd });
    }

    // 兜底:先查知识库
    return this.toolCall("kb0", "retrieval_search", { query: last, top_k: 3 });
  }

  private toolCall(id: string, name: string, args: unknown): LlmResponse {
    const call: ToolCall = { id, name, arguments: args };
    return { message: assistantToolCalls([call]) };
  }
}
