/** Agent Kit 的 TypeScript 对外扩展层。 */

export {
  Envelope, ErrorBody, Kind, FrameReader,
  encodeFrame, helloEnvelope, helloAck, requestEnvelope, responseEnvelope,
  failureEnvelope, cancelEnvelope, eventEnvelope, VERSION, MAX_FRAME,
} from "./protocol";
export {
  Role, SideEffect, ToolCall, ToolCallDelta, Message, ContentPart, ToolSpec, ToolResult, LlmRequest, LlmResponse,
  ModelParams, ResponseFormat, Usage,
  CallContext, CallCancelledError,
  assistant, assistantToolCalls, toolResultMessage, parseMessage, parseLlmRequest,
  normalizeSpec, toolOk, toolError,
} from "./model";
export {
  ContextAssembler, DeltaEmitter, Evaluator, Guardrail, GuardrailStage, GuardrailVerdict, Hook, LlmProvider, MemoryStore,
  PermissionPolicy, Planner, Sandbox, StateStore, Tool, Tracer, Verdict,
  supportsStreaming, completeWith,
} from "./spi";
export { PluginRuntime, PluginOptions } from "./runtime";
export { AgentKit, AgentKitOptions, AgentException, ControlClient, RunResult, RunOptions } from "./entry";
