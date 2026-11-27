/**
 * OpenAI 兼容的模型层适配器（原生 fetch，Node 18+，零运行时依赖）。
 *
 * 支持 OpenAI / Azure / Ollama / vLLM 等所有兼容
 * POST /v1/chat/completions 端点的服务。流式（SSE）、工具调用、自动重试。
 */

import {
  CallContext, DeltaEmitter, LlmProvider, LlmRequest, LlmResponse,
  Message, ModelParams, ResponseFormat, ToolCall, ToolSpec, Usage,
  assistant, assistantToolCalls,
} from "../src";

function applyParams(payload: any, params?: ModelParams | null): void {
  if (!params) return;
  if (params.temperature != null) payload.temperature = params.temperature;
  if (params.top_p != null) payload.top_p = params.top_p;
  if (params.max_tokens != null) payload.max_tokens = params.max_tokens;
  if (params.stop && params.stop.length > 0) payload.stop = params.stop;
  if (params.tool_choice) {
    payload.tool_choice = ["auto", "none", "required"].includes(params.tool_choice)
      ? params.tool_choice
      : { type: "function", function: { name: params.tool_choice } };
  }
  if (params.reasoning_effort) payload.reasoning_effort = params.reasoning_effort;
  if (params.parallel_tool_calls != null) payload.parallel_tool_calls = params.parallel_tool_calls;
}

function applyResponseFormat(payload: any, fmt?: ResponseFormat | null): void {
  if (!fmt) return;
  payload.response_format = {
    type: "json_schema",
    json_schema: { name: fmt.name, schema: fmt.schema, strict: fmt.strict ?? false },
  };
}

function parseUsage(usage: any): Usage | undefined {
  if (!usage || typeof usage !== "object") return undefined;
  return {
    prompt_tokens: usage.prompt_tokens ?? 0,
    completion_tokens: usage.completion_tokens ?? 0,
    total_tokens: usage.total_tokens ?? 0,
    cached_tokens: usage.prompt_tokens_details?.cached_tokens ?? 0,
  };
}

function parseStructured(content: string, fmt?: ResponseFormat | null): unknown {
  if (!fmt || !content) return undefined;
  try {
    return JSON.parse(content);
  } catch {
    return undefined;
  }
}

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

  private toMessages(messages: Message[], statusBar?: string | null): any[] {
    const toContent = (m: Message): any => {
      if (!m.parts || m.parts.length === 0) return m.content;
      const blocks: any[] = [];
      for (const p of m.parts) {
        if (p.type === "text") blocks.push({ type: "text", text: p.text });
        else if (p.type === "image") blocks.push({
          type: "image_url",
          image_url: { url: `data:${p.mime};base64,${p.data}`, detail: p.detail ?? "auto" },
        });
        else if (p.type === "document") blocks.push({ type: "text", text: `[document ${p.name ?? p.mime}]` });
        else if (p.type === "audio") blocks.push({ type: "text", text: `[audio ${p.mime}]` });
      }
      return blocks.length > 0 ? blocks : m.content;
    };
    const out = messages.map((m) => {
      if (m.role === "assistant") {
        const obj: any = { role: "assistant", content: toContent(m) || null };
        if (m.tool_calls && m.tool_calls.length > 0) {
          obj.tool_calls = m.tool_calls.map((tc) => ({
            id: tc.id,
            type: "function",
            function: {
              name: tc.name,
              arguments: JSON.stringify(tc.arguments ?? {}),
            },
          }));
        }
        const reasoning = (m.parts ?? []).filter((p) => p.type === "reasoning")
          .map((p) => (p as any).text ?? "").join("");
        if (reasoning) obj.reasoning_content = reasoning;
        return obj;
      }
      if (m.role === "tool") {
        return { role: "tool", tool_call_id: m.tool_call_id ?? "", content: m.content };
      }
      return { role: m.role, content: toContent(m) };
    });
    // 状态栏放 system 末尾：稳定前缀 + 动态后缀，不破坏 messages 的增量前缀。
    if (statusBar) {
      const sys = out.find((m) => m.role === "system");
      if (sys) {
        sys.content = `${sys.content ?? ""}\n\n${statusBar}`.trim();
      } else {
        out.unshift({ role: "system", content: statusBar });
      }
    }
    return out;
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
    const payload: any = {
      model: this.model,
      messages: this.toMessages(request.messages, request.status_bar),
    };
    if (request.tools.length > 0) payload.tools = this.toTools(request.tools);
    applyParams(payload, request.params);
    applyResponseFormat(payload, request.response_format);

    const resp = await this.fetchApi(payload);
    const body: any = await resp.json();
    const choice = body.choices?.[0]?.message ?? {};

    const toolCalls: ToolCall[] = (choice.tool_calls ?? []).map((tc: any) => ({
      id: tc.id ?? "",
      name: tc.function?.name ?? "",
      arguments: JSON.parse(tc.function?.arguments ?? "{}"),
    }));

    const usage = parseUsage(body.usage);
    const used = usage?.total_tokens ?? 0;
    this.totalTokens += used;
    this.callCount++;

    const content = Array.isArray(choice.content)
      ? choice.content.filter((p: any) => p?.type === "text").map((p: any) => p.text ?? "").join("")
      : (choice.content ?? "");
    const reasoning = choice.reasoning_content ?? choice.reasoning ?? "";
    const parts: any[] = [];
    if (reasoning) parts.push({ type: "reasoning", text: String(reasoning) });
    if (content) parts.push({ type: "text", text: content });
    const msg: Message = toolCalls.length > 0
      ? { role: "assistant", content, tool_calls: toolCalls, ...(parts.length ? { parts } : {}) }
      : { role: "assistant", content, ...(parts.length ? { parts } : {}) };
    return {
      message: msg,
      total_tokens: used,
      usage,
      finish_reason: body.choices?.[0]?.finish_reason ?? null,
      structured: parseStructured(content, request.response_format),
    };
  }

  async completeStream(ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter): Promise<LlmResponse> {
    const payload: any = {
      model: this.model,
      messages: this.toMessages(request.messages, request.status_bar),
      stream: true,
      // 让兼容端点把 usage 放进末尾 chunk（OpenAI 默认不返回）。
      stream_options: { include_usage: true },
    };
    if (request.tools.length > 0) payload.tools = this.toTools(request.tools);
    applyParams(payload, request.params);
    applyResponseFormat(payload, request.response_format);

    const resp = await this.fetchApi(payload);
    const reader = resp.body!.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    let text = "";
    let reasoning = "";
    const toolCalls: Record<number, { id: string; name: string; arguments: string }> = {};
    let usage: Usage | undefined;
    let finishReason: string | null = null;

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
          if (chunk.usage) usage = parseUsage(chunk.usage);
          if (chunk.choices?.[0]?.finish_reason) finishReason = chunk.choices[0].finish_reason;
          const delta = chunk.choices?.[0]?.delta;
          const piece = delta?.content;
          if (piece) {
            text += piece;
            deltas.text(piece);
          }
          const r = delta?.reasoning_content ?? delta?.reasoning;
          if (r) {
            reasoning += r;
            deltas.reasoning?.(r);
          }
          for (const tc of delta?.tool_calls ?? []) {
            const idx = tc.index ?? 0;
            if (!toolCalls[idx]) toolCalls[idx] = { id: "", name: "", arguments: "" };
            const id = tc.id;
            const name = tc.function?.name;
            const arg = tc.function?.arguments ?? "";
            if (id) toolCalls[idx].id = id;
            if (name) toolCalls[idx].name = name;
            if (arg) toolCalls[idx].arguments += arg;
            if (id || name || arg) {
              deltas.toolCall?.({ index: idx, id, name, arguments_delta: arg });
            }
          }
        } catch { /* skip malformed chunks */ }
      }
    }

    const used = usage?.total_tokens ?? 0;
    this.totalTokens += used;
    this.callCount++;
    const calls: ToolCall[] = Object.keys(toolCalls).map(Number).sort((a, b) => a - b).map((idx) => {
      const tc = toolCalls[idx];
      let args: unknown = {};
      try { args = tc.arguments ? JSON.parse(tc.arguments) : {}; } catch { args = {}; }
      return { id: tc.id, name: tc.name, arguments: args };
    });
    const parts: any[] = [];
    if (reasoning) parts.push({ type: "reasoning", text: reasoning });
    if (text) parts.push({ type: "text", text });
    const message: Message = calls.length > 0
      ? { role: "assistant", content: text, tool_calls: calls, ...(parts.length ? { parts } : {}) }
      : { role: "assistant", content: text, ...(parts.length ? { parts } : {}) };
    return {
      message,
      total_tokens: used,
      usage,
      finish_reason: finishReason,
      structured: parseStructured(text, request.response_format),
    };
  }
}
