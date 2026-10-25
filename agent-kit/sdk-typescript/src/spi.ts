/** 对外扩展层的抽象接口（SPI）。与 Rust `contracts`、Java/Python 的 SPI 一一对应。
 * 当前管线已接通的槽位：llm（replace）与 tools（add）。 */

import { CallContext, LlmRequest, LlmResponse, ToolResult, ToolSpec } from "./model";

/** 流式输出的出口：模型层把文本增量经它发给基座（llm.delta 事件）。 */
export interface DeltaEmitter {
  text(delta: string): void;
}

export interface LlmProvider {
  name(): string;
  complete(ctx: CallContext, request: LlmRequest): LlmResponse | Promise<LlmResponse>;
  /** 是否提供真正的流式增量；为真时内核走 completeStream。 */
  streaming?(): boolean;
  /** 流式调用：增量文本经 deltas 发出，返回值等价 complete 的结果。
   * 缺省实现退化为非流式：调用 complete 后一次性发出全部文本。 */
  completeStream?(ctx: CallContext, request: LlmRequest, deltas: DeltaEmitter): LlmResponse | Promise<LlmResponse>;
}

export function supportsStreaming(p: LlmProvider): boolean {
  return p.streaming?.() === true;
}

export async function completeWith(p: LlmProvider, ctx: CallContext, request: LlmRequest, deltas?: DeltaEmitter): Promise<LlmResponse> {
  if (deltas && p.completeStream) {
    return p.completeStream(ctx, request, deltas);
  }
  const resp = await p.complete(ctx, request);
  if (deltas && resp.message.content) {
    deltas.text(resp.message.content);
  }
  return resp;
}

/** 工具。多实现槽位：与内置工具及其他插件的工具并存，名字不能冲突。
 * invoke 可能被并发调用（同一步的只读工具并行）。 */
export interface Tool {
  spec(): ToolSpec;
  invoke(ctx: CallContext, args: unknown): ToolResult | Promise<ToolResult>;
}


/** 权限裁决结果。 */
export class Verdict {
  constructor(readonly decision: "allow" | "ask" | "deny", readonly reason = "") {}

  static allow() { return new Verdict("allow"); }
  static ask(reason: string) { return new Verdict("ask", reason); }
  static deny(reason: string) { return new Verdict("deny", reason); }
}

/** 权限策略(replace 槽位,经管线):引擎每次工具调用前询问。
 * fail-closed:实现抛异常 = 引擎按 deny 处理。 */
export interface PermissionPolicy {
  check(ctx: CallContext, tool: string, sideEffect: string, args: unknown): Verdict;
}

/** 工具调用前后拦截(intercept 槽位,经管线)。
 * fail-open:实现抛异常 = 引擎跳过该 hook。
 * before 阶段返回字符串 = 拦截;返回 null/undefined = 放行。 */
export interface Hook {
  onTool(ctx: CallContext, phase: "before" | "after", tool: string, callId: string,
         args?: unknown, resultPreview?: string, isError?: boolean): string | null | void;
}
