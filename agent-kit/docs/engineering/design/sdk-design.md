# 三语言 SDK 设计

> 代码：`sdk-java/`、`sdk-python/agentkit/`、`sdk-typescript/src/`。使用指南：[sdk-development](../../guides/sdk-development.md)。

## 分层（三语言对等）

```
entry      AgentKit：入口门面——拉起基座子进程 / 控制通道 / run·resume·evaluate·scratchPut·status·close
runtime    PluginRuntime：插件端——hello 握手声明槽位 + serve() 分发管线方法（deadline 前置检查）
spi        契约接口：Tool / LlmProvider / Hook(六类) / PermissionPolicy / ContextAssembler /
           Planner / MemoryStore / Evaluator / Guardrail / Sandbox / StateStore / Tracer / DeltaEmitter
adapters   OpenAI / Anthropic / Gemini 适配器（把 SPI 接到具体模型 API；后两者为 Python 参考实现）
protocol   帧编解码 + Envelope（与基座 transport 对齐）
model      Message / Role / ToolSpec / ToolResult / CallContext / LlmRequest/Response /
           ModelParams / ResponseFormat / Usage
```

## 入口（AgentKit）

- **启动**：spawn `agent-kit serve` 子进程 → 等 stdout `AGENT_KIT_READY <addr>` → 控制通道握手。
- **run**：`RunOptions(profile, sessionId, roles)` → `agent.run` 请求 → RunResult（status/answer/steps/events/resume_token/suspended 助手）。
- **resume / evaluate / scratchPut/Get / status / basePid / close**。`evaluate(tasks, k, judge?, profile?)` 编排在入口进程内，run 可注入桩测试。
- **Java 特有**：`AutoCloseable`；`RunFn(input, profile)` 函数接口注入点；judge 异常只挂当次。

## 插件端（PluginRuntime）

- `connect(host, port)` → hello（声明 implements 槽位列表）→ `hello_ack`（accepted/rejected/capabilities）。
- `serve()` 分发循环：`permission.check` → Verdict；`hooks.on_*` 六类；各槽位方法。**deadline 前置检查**：过期请求直接 `deadline_exceeded` 失败，不进用户代码。
- 取消：收到 cancel 帧 → 插件端中止在途方法。

## Parity 约定（测试锁定）

| 语义 | 锚定 |
|---|---|
| judge 异常只挂当次、批次继续 | Java `evaluateJudgeExceptionFailsOnlyThatRun`；Py/TS 同语义 |
| 默认 profile / 任务 profile 透传（空串视同未设置） | 三语言 evaluate 测试各自断言透传序列 |
| `how` 报实际匹配前缀、未知前缀 contains、空白语义 | `evaluateWhitespaceSemanticsMatchKernelAndOtherSdks`（Java）等 |
| `k < 1` 拒绝 | 三语言 |
| 挂起/恢复助手（suspended()/resumeToken） | 三语言 |

## 测试布局

- Python：`tests/test_entry.py`（8，含 evaluate 编排/控制并发）、`tests/test_runtime.py`（14，插件管线/心跳）、`tests/test_protocol.py`（8，帧编解码），另有 adapters/检索/guardrails/PG/TLS——合计 44。
- TypeScript：`test/entry.test.ts`（6）、`test/runtime.test.ts`（15）、`test/protocol.test.ts`（6）、`test/plugin-tls.test.ts`（1）——node:test，合计 28。
- Java：JUnit5——`AgentKitTest`（编排 7）、`PluginRuntimeTest`（管线/槽位 15）、`ControlClientTest`（5）、协议与模型单测（Envelope 6 / FrameCodec 4 / CallContext 3）——合计 40。
