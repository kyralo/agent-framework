/** 对外扩展层的抽象接口（SPI）。与 Rust `contracts`、Java/Python 的 SPI 一一对应。
 * 当前管线已接通的槽位：llm（replace）与 tools（add）。 */

import { CallContext, LlmRequest, LlmResponse, ToolCallDelta, ToolResult, ToolSpec } from "./model";

/** 流式输出的出口：模型层把文本/推理/工具调用分片经它发给基座（llm.delta 事件）。 */
export interface DeltaEmitter {
  text(delta: string): void;
  /** 推理/thinking 增量（v2；旧实现可忽略）。 */
  reasoning?(delta: string): void;
  /** 工具调用分片（v2；旧实现可忽略）。 */
  toolCall?(delta: ToolCallDelta): void;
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

/** 拦截 hooks(intercept 槽位,经管线)。
 * fail-open:实现抛异常 = 引擎跳过该 hook。
 * before 阶段返回字符串 = 拦截;返回 null/undefined = 放行。
 * 内核转发六类挂点;onRun/onLlm 为可选实现(缺省 = 不参与该挂点)。 */
export interface Hook {
  onTool(ctx: CallContext, phase: "before" | "after", tool: string, callId: string,
         args?: unknown, resultPreview?: string, isError?: boolean): string | null | void;
  /** run 级:before 返回字符串 = 拦截整个任务;after 提供 status/steps/answer 预览。 */
  onRun?(ctx: CallContext, phase: "before" | "after", input?: string, status?: string,
         steps?: number, answerPreview?: string): string | null | void;
  /** LLM 级:before 返回 { messages } = 改写请求;返回字符串 = 拦截;null/undefined = 放行。 */
  onLlm?(ctx: CallContext, phase: "before" | "after", messages?: unknown, tools?: unknown,
         responsePreview?: string): string | { messages: unknown } | null | void;
  /** 上下文级(组装后、发送前):返回 { messages } = 整体替换上下文;返回字符串 = 拦截。 */
  onContext?(ctx: CallContext, messages?: unknown, tools?: unknown,
             statusBar?: string | null): string | { messages: unknown } | null | void;
  /** 记忆写入(model/engine/experience 三来源):返回字符串 = 拒绝写入(reason)。 */
  onMemoryWrite?(ctx: CallContext, source?: string, key?: string, value?: string): string | null | void;
  /** 记忆读取出站过滤:返回过滤后的数组。默认原样放行。 */
  onMemoryRead?(ctx: CallContext, query?: string, results?: unknown[]): unknown[] | void;
  /** 运行挂起/恢复通知。仅观察。 */
  onSuspend?(ctx: CallContext, reason?: string): void;
  onResume?(ctx: CallContext, approved?: boolean): void;
}

/** 上下文组装（replace 槽位，经管线）：内核 fail-open——抛异常/返回 null 回退内置组装器。 */
export interface ContextAssembler {
  assemble(system: string | null, history: unknown[], memoryNotes: string[], budgetChars: number): unknown[];
}

/** 任务规划（replace 槽位，经管线）：错误透传——规划失败会使 run 失败。 */
export interface Planner {
  plan(goal: string): string[];
}

/** 追踪（replace 槽位，经管线）：fail-open。 */
export interface Tracer {
  span(ctx: CallContext, name: string, detail: string): void;
}

/** 内容策略（add 槽位，经管线）：fail-closed——异常/未知 verdict 由内核按拒绝处理。 */
export type GuardrailStage = "input" | "llm_output" | "tool_args" | "tool_result";

export interface GuardrailVerdict {
  verdict: "allow" | "block";
  reason?: string;
}

export interface Guardrail {
  /** 同一插件的多条策略可在实现内部聚合；内核负责跨插件并行。 */
  check(ctx: CallContext, stage: GuardrailStage, payload: unknown): GuardrailVerdict | Promise<GuardrailVerdict>;
}

/** 评测判分（replace 槽位，经管线）：fail-closed——失败按 FAIL 处理。 */
export interface Evaluator {
  evaluate(expected: string, actual: string): { passed: boolean; detail?: string };
}

/** 长期记忆（replace 槽位，经管线）：错误透传。 */
export interface MemoryStore {
  remember(key: string, value: string): void;
  recall(query: string): string[];
}

/** 隔离执行（replace 槽位，经管线）：内核注册 run_command 工具；超时/输出上限由实现负责。 */
export interface Sandbox {
  exec(command: string): { stdout: string; stderr: string; exit_code: number };
}

/** 检查点/草稿区（replace 槽位，经管线）：状态为不透明对象（内核 RunState 形状）；错误透传。 */
export interface StateStore {
  saveRun(state: unknown): void;
  loadRun(runId: string): unknown | null;
  saveScratch(sessionId: string, scratch: unknown): void;
  loadScratch(sessionId: string): unknown | null;
}
