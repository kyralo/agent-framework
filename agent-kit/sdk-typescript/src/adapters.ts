/**
 * OpenAI 兼容的模型层适配器（原生 fetch，Node 18+，零运行时依赖）。
 *
 * 支持 OpenAI / Azure / Ollama / vLLM 等所有兼容
 * POST /v1/chat/completions 端点的服务。流式（SSE）、工具调用、自动重试。
 */

import {
  CallContext, DeltaEmitter, LlmProvider, LlmRequest, LlmResponse,
  Message, ToolCall, ToolSpec,
  assistant, assistantToolCalls,
} from "../src";

export interface OpenAIOptions {
  baseUrl?: string;
  apiKey?: string;
  model?: string;
  maxRetries?: number;
  retryBackoffMs?: number;
  timeoutMs?: number;
}

export class OpenAIAdapter implements LlmProvider {
  private readonly baseUrl: string;
  private readonly apiKey: string;
  private readonly model: string;
  private readonly maxRetries: number;
  private readonly retryBackoffMs: number;
  private readonly timeoutMs: number;

  public totalTokens = 0;
  public callCount = 0;

  constructor(opts: OpenAIOptions = {}) {
    this.baseUrl = (opts.baseUrl ?? "https://api.openai.com/v1").replace(/\/$/, "");
    this.apiKey = opts.apiKey ?? process.env.OPENAI_API_KEY ?? "";
    this.model = opts.model ?? "gpt-4o-mini";
    this.maxRetries = opts.maxRetries ?? 3;
    this.retryBackoffMs = opts.retryBackoffMs ?? 1000;
    this.timeoutMs = opts.timeoutMs ?? 120_000;
  }

  name(): string {
    return `openai:${this.model}`;
  }

  streaming(): boolean {
    return true;
  }

  // ---- 消息格式转换 ----

  private toMessages(messages: Message[]): any[] {
    return messages.map((m) => {
      if (m.role === "assistant" && m.tool_calls && m.tool_calls.length > 0) {
        return {
          role: "assistant",
          content: m.content || null,
          tool_calls: m.tool_calls.map((tc) => ({
            id: tc.id,
            type: "function",
            function: {
              name: tc.name,
              arguments: JSON.stringify(tc.arguments ?? {}),
            },
          })),
        };
      }
      if (m.role === "tool") {
        return { role: "tool", tool_call_id: m.tool_call_id ?? "", content: m.content };
      }
      return { role: m.role, content: m.content };
    });
  }

  private toTools(tools: ToolSpec[]): any[] {
    return tools.map((t) => ({
      type: "function",
      function: {
        name: t.name,
        description: t.description ?? "",
        parameters: t.parameters ?? { type: "object", properties: {} },
      },
    }));
  }

  // ---- HTTP（带重试） ----

  private async fetchApi(payload: any): Promise<Response> {
    const url = `${this.baseUrl}/chat/completions`;
    const init: RequestInit = {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${this.apiKey}`,
      },
      body: JSON.stringify(payload),
      signal: AbortSignal.timeout(this.timeoutMs),
    };
    let lastErr: unknown;
    for (let attempt = 0; attempt <= this.maxRetries; attempt++) {
      try {
        const resp = await fetch(url, init);
        if (!resp.ok) {
          const body = await resp.text().catch(() => "");
          throw new Error(`HTTP ${resp.status}: ${body}`);
        }
        return resp;
      } catch (e) {
        lastErr = e;
        if (attempt < this.maxRetries) {
          const delay = this.retryBackoffMs * (2 ** attempt);
          process.stderr.write(`[openai] attempt ${attempt + 1} failed (${e}), retrying in ${delay}ms\n`);
          await new Promise((r) => setTimeout(r, delay));
        }
      }
    }
    throw new Error(`OpenAI adapter failed after ${this.maxRetries + 1} attempts: ${lastErr}`);
  }

  // ---- LlmProvider ----

  async complete(_ctx: CallContext, request: LlmRequest): Promise<LlmResponse> {
    const payload: any = { model: this.model, messages: this.toMessages(request.messages) };
    if (request.tools.length > 0) payload.tools = this.toTools(request.tools);

    const resp = await this.fetchApi(payload);
    const body: any = await resp.json();
    const choice = body.choices?.[0]?.message ?? {};

    const toolCalls: ToolCall[] = (choice.tool_calls ?? []).map((tc: any) => ({
      id: tc.id ?? "",
      name: tc.function?.name ?? "",
      arguments: JSON.parse(tc.function?.arguments ?? "{}"),
    }));

    this.totalTokens += body.usage?.total_tokens ?? 0;
    this.callCount++;

    const msg = toolCalls.length > 0
      ? assistantToolCalls(toolCalls)
      : assistant(choice.content ?? "");
    return { message: msg };
  }

  async completeStream(ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter): Promise<LlmResponse> {
    const payload: any = {
      model: this.model,
      messages: this.toMessages(request.messages),
      stream: true,
    };
    if (request.tools.length > 0) payload.tools = this.toTools(request.tools);

    const resp = await this.fetchApi(payload);
    const reader = resp.body!.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    let text = "";

    while (true) {
      if (ctx.cancelled()) break;
      const { done, value } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      const lines = buf.split("\n");
      buf = lines.pop() ?? "";
      for (const line of lines) {
        if (!line.startsWith("data: ")) continue;
        const data = line.slice(6);
        if (data === "[DONE]") { buf = ""; break; }
        try {
          const chunk: any = JSON.parse(data);
          const piece = chunk.choices?.[0]?.delta?.content;
          if (piece) {
            text += piece;
            deltas.text(piece);
          }
        } catch { /* skip malformed chunks */ }
      }
    }

    this.callCount++;
    return { message: assistant(text) };
  }
}
