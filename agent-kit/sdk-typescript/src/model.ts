/** 跨层共享的数据模型。字段名即线上协议字段名（snake_case JSON），
 * 与 Rust 侧 `contracts::model` 一一对应。 */

export type Role = "system" | "user" | "assistant" | "tool";
export type SideEffect = "read" | "write" | "dangerous";

export interface ToolCall {
  id: string;
  name: string;
  arguments: unknown;
}

/** 工具调用流式分片。 */
export interface ToolCallDelta {
  index: number;
  id?: string;
  name?: string;
  arguments_delta?: string;
}

/** 多模态/推理内容块；content 始终是文本投影，parts 非空时由 v2 adapter 优先使用。 */
export type ContentPart =
  | { type: "text"; text: string }
  | { type: "image"; mime: string; data: string; detail?: string }
  | { type: "document"; mime: string; data: string; name?: string }
  | { type: "audio"; mime: string; data: string }
  | { type: "reasoning"; text: string; signature?: string };

export interface Message {
  role: Role;
  content: string;
  tool_calls?: ToolCall[];
  tool_call_id?: string;
  parts?: ContentPart[];
}

export function assistant(content: string): Message {
  return { role: "assistant", content };
}

export function assistantToolCalls(calls: ToolCall[], parts?: ContentPart[]): Message {
  return { role: "assistant", content: "", tool_calls: calls, ...(parts && parts.length ? { parts } : {}) };
}

export function toolResultMessage(callId: string, content: string, parts?: ContentPart[]): Message {
  return { role: "tool", content, tool_call_id: callId, ...(parts && parts.length ? { parts } : {}) };
}

export function parseMessage(d: any): Message {
  return {
    role: d.role as Role,
    content: d.content ?? "",
    tool_calls: (d.tool_calls ?? []).map((c: any) => ({ id: c.id, name: c.name, arguments: c.arguments })),
    tool_call_id: d.tool_call_id,
    ...(Array.isArray(d.parts) && d.parts.length ? { parts: d.parts } : {}),
  };
}

/** 工具自描述；side_effect 决定权限走向，timeout_ms 由内核强制执行。 */
export interface ToolSpec {
  name: string;
  description?: string;
  parameters?: unknown;
  side_effect?: SideEffect;
  timeout_ms?: number;
}

export function normalizeSpec(spec: ToolSpec): ToolSpec {
  return {
    name: spec.name,
    description: spec.description ?? "",
    parameters: spec.parameters ?? {},
    side_effect: spec.side_effect ?? "read",
    timeout_ms: spec.timeout_ms ?? 5000,
  };
}

export interface ToolResult {
  content: string;
  is_error: boolean;
  parts?: ContentPart[];
}

export function toolOk(content: string, parts?: ContentPart[]): ToolResult {
  return { content, is_error: false, ...(parts && parts.length ? { parts } : {}) };
}

/** 错误以模型可读的文本回传，让模型有机会自我修正。 */
export function toolError(content: string): ToolResult {
  return { content, is_error: true };
}

export interface ModelParams {
  temperature?: number;
  top_p?: number;
  max_tokens?: number;
  stop?: string[];
  tool_choice?: string;
  reasoning_effort?: string;
  parallel_tool_calls?: boolean;
}

export interface ResponseFormat {
  name: string;
  schema: unknown;
  strict?: boolean;
}

export interface Usage {
  prompt_tokens?: number;
  completion_tokens?: number;
  total_tokens?: number;
  cached_tokens?: number;
}

export interface LlmRequest {
  messages: Message[];
  tools: ToolSpec[];
  /** 引擎每步生成的独立状态栏；不进 messages，由 adapter 放到 system 尾部。 */
  status_bar?: string | null;
  params?: ModelParams | null;
  response_format?: ResponseFormat | null;
}

export function parseLlmRequest(d: any): LlmRequest {
  return {
    messages: (d.messages ?? []).map(parseMessage),
    tools: (d.tools ?? []).map(normalizeSpec),
    status_bar: d.status_bar ?? null,
    params: d.params ?? null,
    response_format: d.response_format ?? null,
  };
}

export interface LlmResponse {
  message: Message;
  /** provider 上报的 token 用量；0/缺省表示未上报。 */
  total_tokens?: number;
  usage?: Usage | null;
  finish_reason?: string | null;
  structured?: unknown;
}

/** 内核已取消这次调用时抛出。 */
export class CallCancelledError extends Error {
  constructor() {
    super("call cancelled by the engine");
  }
}

/** 基座随每次调用透传的上下文。
 * 内核超时后会发 cancel 帧：运行时把对应的调用标记为已取消，
 * 长任务应轮询 cancelled() 或在合适的间隙调用 checkCancelled() 提前退出。 */
export class CallContext {
  private cancelledFlag = false;

  readonly traceId: string;
  readonly runId: string;
  readonly idempotencyKey: string;
  /** 主体的角色（RBAC），由基座随调用透传。 */
  readonly roles: string[];

  constructor(traceId: string, runId: string, idempotencyKey: string, roles?: string[]) {
    this.traceId = traceId ?? "";
    this.runId = runId ?? "";
    this.idempotencyKey = idempotencyKey ?? "";
    this.roles = roles ?? [];
  }

  cancelled(): boolean {
    return this.cancelledFlag;
  }

  checkCancelled(): void {
    if (this.cancelledFlag) {
      throw new CallCancelledError();
    }
  }

  /** 由运行时在收到 cancel 帧时调用；业务实现不需要。 */
  markCancelled(): void {
    this.cancelledFlag = true;
  }
}
