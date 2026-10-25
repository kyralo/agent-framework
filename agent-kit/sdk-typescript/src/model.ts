/** 跨层共享的数据模型。字段名即线上协议字段名（snake_case JSON），
 * 与 Rust 侧 `contracts::model` 一一对应。 */

export type Role = "system" | "user" | "assistant" | "tool";
export type SideEffect = "read" | "write" | "dangerous";

export interface ToolCall {
  id: string;
  name: string;
  arguments: unknown;
}

export interface Message {
  role: Role;
  content: string;
  tool_calls?: ToolCall[];
  tool_call_id?: string;
}

export function assistant(content: string): Message {
  return { role: "assistant", content };
}

export function assistantToolCalls(calls: ToolCall[]): Message {
  return { role: "assistant", content: "", tool_calls: calls };
}

export function toolResultMessage(callId: string, content: string): Message {
  return { role: "tool", content, tool_call_id: callId };
}

export function parseMessage(d: any): Message {
  return {
    role: d.role as Role,
    content: d.content ?? "",
    tool_calls: (d.tool_calls ?? []).map((c: any) => ({ id: c.id, name: c.name, arguments: c.arguments })),
    tool_call_id: d.tool_call_id,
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
}

export function toolOk(content: string): ToolResult {
  return { content, is_error: false };
}

/** 错误以模型可读的文本回传，让模型有机会自我修正。 */
export function toolError(content: string): ToolResult {
  return { content, is_error: true };
}

export interface LlmRequest {
  messages: Message[];
  tools: ToolSpec[];
}

export function parseLlmRequest(d: any): LlmRequest {
  return {
    messages: (d.messages ?? []).map(parseMessage),
    tools: (d.tools ?? []).map(normalizeSpec),
  };
}

export interface LlmResponse {
  message: Message;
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
