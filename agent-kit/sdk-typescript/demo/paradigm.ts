/**
 * 四范式流水线演示：Planning → Tool Use → Multi-agent → Reflection。
 * 一条 LLM 按消息内容路由三种角色（writer / checker / critic），不是并列调用。
 */

import {
  CallContext, DeltaEmitter, LlmProvider, LlmRequest, LlmResponse, Message,
  Role, Tool, ToolResult, ToolSpec, toolOk,
  assistant, assistantToolCalls,
} from "../src";

export class ParadigmLlm implements LlmProvider {
  private writerCalls = 0;

  name(): string { return "paradigm-llm"; }

  complete(_ctx: CallContext, request: LlmRequest): LlmResponse {
    const msgs = request.messages;
    const all = msgs.map((m) => m.content).join(" ");
    const last = msgs[msgs.length - 1];

    // ---- critic（评审门子运行）：消息里有 review-gate 格式化文本 ----
    if (all.includes("请审查")) {
      if (all.includes("v1")) {
        return { message: assistant("REVIEW: add error handling and retry logic") };
      }
      return { message: assistant("PASS: spec is complete") };
    }

    // ---- checker（delegate 子运行）：用户消息以 check: 开头 ----
    const lastUser = [...msgs].reverse().find((m) => m.role === "user")?.content ?? "";
    if (lastUser.startsWith("check:")) {
      const hasTool = msgs.length >= 2 && msgs[msgs.length - 2].role === "tool";
      if (hasTool) {
        return { message: assistant("CHECK: passed, data is consistent") };
      }
      return { message: assistantToolCalls([{
        id: "chk1", name: "team_note_write",
        arguments: { text: "checker verified: data source is reliable" },
      }]) };
    }

    // ---- writer（根运行）：按步推进流水线 ----
    this.writerCalls++;
    const doneTools = msgs.flatMap((m) => m.tool_calls ?? []).map((tc) => tc.name);

    if (!doneTools.includes("todo_write")) {
      return { message: assistantToolCalls([{
        id: "plan1", name: "todo_write",
        arguments: { todos: [
          { text: "gather requirements", status: "pending" },
          { text: "delegate check", status: "pending" },
          { text: "write spec", status: "pending" },
        ] },
      }]) };
    }
    if (!doneTools.includes("fetch_data")) {
      return { message: assistantToolCalls([{
        id: "fetch1", name: "fetch_data", arguments: { topic: "api design" },
      }]) };
    }
    if (!doneTools.includes("delegate")) {
      return { message: assistantToolCalls([{
        id: "del1", name: "delegate",
        arguments: { profile: "checker", input: "check: api design data" },
      }]) };
    }
    if (this.writerCalls <= 4) {
      return { message: assistant("SPEC v1: basic API design with endpoints and data models") };
    }
    return { message: assistant(
      "SPEC v2: complete API design with error handling, retry logic, rate limiting, and monitoring") };
  }
}

export class FetchDataTool implements Tool {
  spec(): ToolSpec {
    return {
      name: "fetch_data",
      description: "Fetch data for a topic.",
      parameters: { type: "object", properties: { topic: { type: "string" } }, required: ["topic"] },
      side_effect: "read",
      timeout_ms: 2000,
    };
  }

  invoke(_ctx: CallContext, args: any): ToolResult {
    return toolOk(`data for ${args?.topic ?? ""}: 3 endpoints, 2 models, 1 auth flow`);
  }
}
