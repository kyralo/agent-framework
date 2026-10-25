/** 演示用的"模型"：不调用任何真实模型，行为确定（与 Python DemoLlm 同语义）。
 *
 * - `greet X` -> 调 greet 工具
 * - `save X` -> 调写类工具 save_note（需要人工审批，运行会挂起）
 * - 工具返回后复述结果；其他输入回显
 *
 * 声明了流式能力：最终文本按 8 字符一段经 DeltaEmitter 增量发出，演示 llm.delta。
 */

import { CallContext, DeltaEmitter, LlmProvider, LlmRequest, LlmResponse, assistant, assistantToolCalls } from "../src";

function toolCall(name: string, args: Record<string, unknown>) {
  return { id: "ts-call-1", name, arguments: args };
}

export class DemoLlm implements LlmProvider {
  name(): string {
    return "ts-demo-llm";
  }

  streaming(): boolean {
    return true;
  }

  complete(_ctx: CallContext, request: LlmRequest): LlmResponse {
    const last = [...request.messages].reverse().find((m) => m.role !== "system") ?? request.messages[request.messages.length - 1];
    if (last.role === "tool") {
      return { message: assistant(`[ts-llm] tool said: ${last.content}`) };
    }
    const text = last.content;
    if (text.startsWith("greet ")) {
      return { message: assistantToolCalls([toolCall("greet", { name: text.slice("greet ".length) })]) };
    }
    if (text.startsWith("save ")) {
      return { message: assistantToolCalls([toolCall("save_note", { text: text.slice("save ".length) })]) };
    }
    return { message: assistant(`[ts-llm] echo: ${text}`) };
  }

  completeStream(ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter): LlmResponse {
    const resp = this.complete(ctx, request);
    const text = resp.message.content;
    for (let i = 0; i < text.length; i += 8) {
      if (ctx.cancelled()) {
        break; // 内核已取消这次调用，不再生成
      }
      deltas.text(text.slice(i, i + 8));
    }
    return resp;
  }
}
