# 契约与接口汇总

`core/src/contracts/` 是协议的类型来源：每个功能模块（槽位）一个 trait，加上跨层共享的数据模型。
引擎依赖契约，内置实例（`core/src/defaults/`）只依赖契约，Java SDK 的 `spi` 包与之一一对应。
本文按槽位汇总全部接口：签名、语义、内置实现与降级策略。协议帧格式见 [protocol.md](protocol.md)。

## 总览

| 层 | 槽位 | trait | 基数 | 扩展模式 | 内置实现 | 管线 |
| --- | --- | --- | --- | --- | --- | --- |
| capability | `llm` | `LlmProvider` | 单实现 | replace | `echo` | ✅ 已接通 |
| capability | `tools` | `Tool` | 多实现 | add | `clock`、`mcp`、`read_reference`、`todo_write`、`file_read`、`file_edit`、`file_write`、`team_note_write`、`team_note_read`、`tool_detail`、`retrieval_add`、`retrieval_search`、`memory_write`、`memory_read`、`skill_load`、`git_status`、`git_diff`、`git_commit`、`code_search` | ✅ 已接通 |
| capability | `context` | `ContextAssembler` | 单实现 | replace | `simple`、`budget`、`layered` | ✅ 已接通（fail-open 回退内置组装器） |
| capability | `memory` | `MemoryStore` | 单实现 | replace | `in_memory` | ✅ 已接通（错误按契约透传） |
| capability | `planner` | `Planner` | 单实现 | replace | `noop` | ✅ 已接通（错误按契约透传） |
| policy | `permission` | `PermissionPolicy` | 单实现 | replace | `read_only`、`rbac` | ✅ 已接通（fail-closed） |
| policy | `hooks` | `Hook` | 多实现 | intercept | `logging` | ✅ 已接通（fail-open，六类挂点全转发） |
| policy | `guardrails` | `Guardrail` | 多实现 | add | `rules` | ✅ 已接通（fail-closed，四阶段并行） |
| policy | `tracer` | `Tracer` | 单实现 | replace | `stderr`、`otlp` | ✅ 已接通（fail-open） |
| policy | `evals` | `Evaluator` | 单实现 | replace | `contains` | ✅ 已接通（fail-closed） |
| foundation | `state_store` | `StateStore` | 单实现 | replace | `in_memory`、`file`、`sqlite` | ✅ 已接通（错误透传；事件日志/run_index/blob 引用日志在本地 sqlite 日志库，全后端可用；blob GC 周期执行：journal + TTL + 空日志保护） |
| foundation | `sandbox` | `Sandbox` | 单实现 | replace | `deny`、`local` | ✅ 已接通（`local`/扩展注册内置 `run_command` 工具） |

引擎自身（transport、supervisor、registry、guard、loop、state）不是槽位；接入层 `Frontend` 由运行环境选择（CLI / 控制连接），也不是槽位。

所有 trait 的共同约束：`Send + Sync`（引擎在多线程中持有它们；并行工具调用会并发调用 `Tool`）。
方法均为同步签名；可取消性通过管线帧表达（见 protocol.md），不进 trait。

## 共享数据模型（`contracts/model.rs`）

字段名即线上协议字段名（snake_case JSON），Java SDK `model` 包一一对应。

| 类型 | 字段 | 说明 |
| --- | --- | --- |
| `Role` | `system` / `user` / `assistant` / `tool` | 消息角色 |
| `Message` | `role, content, tool_calls[], tool_call_id?, parts[]?` | 一条消息；assistant 消息可带工具调用，tool 消息带对应调用 id；`parts` 为多模态/推理内容块（空表示纯文本，`content` 是文本投影） |
| `ToolCall` | `id, name, arguments` | 一次工具调用；`id` 与 `run_id` 组成幂等键 |
| `ToolCallDelta` | `index, id?, name?, arguments_delta` | 工具调用流式分片；id/name 可能只在首片出现 |
| `ContentPart` | `type` + `text/mime/data/detail/name/signature` | `text/image/document/audio/reasoning`；reasoning 的 signature 需在工具循环中原样回传 |
| `ToolSpec` | `name, description, parameters, side_effect, timeout_ms` | 工具自描述；`side_effect ∈ read/write/dangerous` 决定权限走向；`timeout_ms` 由引擎强制执行 |
| `ToolResult` | `content, is_error, parts[]?` | 错误也以模型可读的文本回传，让模型自我修正；`parts` 支持截图/文档等多模态结果 |
| `LlmRequest` | `messages[], tools[], status_bar?, params?, response_format?` | 一次模型调用：组装后的上下文 + 可见工具；状态栏为独立字段（不进历史，改写不破坏增量与缓存）；`params` 为采样参数，`response_format` 为结构化输出要求 |
| `LlmResponse` | `message, total_tokens?, usage?, finish_reason?, structured?` | 模型返回的一条 assistant 消息；`usage` 为 token 明细（引擎优先使用），`structured` 为 adapter 已解析的结构化输出（引擎也会从 content 解析） |
| `ModelParams` | `temperature?, top_p?, max_tokens?, stop[], tool_choice?, reasoning_effort?, parallel_tool_calls?` | 单次调用的采样参数；缺省用 provider 默认值 |
| `ResponseFormat` | `name, schema, strict?` | 结构化输出 JSON Schema；引擎在最终答案上校验，失败触发一次纠正轮 |
| `Usage` | `prompt_tokens, completion_tokens, total_tokens, cached_tokens` | provider 上报的 token 明细；旧事件日志缺省 0 |
| `CallCtx` | `session_id, run_id, call_id, trace_id, roles` | 贯穿每次调用的上下文；`idempotency_key() = run_id:call_id`；`roles` 为主体的 RBAC 角色 |
| `ToolResult` | `content, is_error, reference?, parts[]?` | `reference`（id/size/checksum/kind）在结果超过 `limits.result_ref_bytes` 溢盘时由内核填写，历史留摘要，模型用内置 `read_reference` 工具按需读取；`parts` 原样保留多模态结果 |
| `RunState` | 见下 | 一次运行的完整状态，同时是检查点内容 |
| `Cursor` | `await_model / run_tools{next} / done` | 内循环状态机游标，每次迁移存一次检查点 |
| `Suspension` | `reason, call_id, tool, nonce` | 挂起信息；`run_id:nonce` 组成一次性恢复令牌 |

`RunState`：`run_id, parent_run_id, session_id, profile, depth, input, messages, notes, steps, cursor, status, pending_calls, answer, suspended, approved_call, roles, todos, revisions, output_retries, used_tokens, used_cost_micros, started_at_ms, continue_session, failure`（`roles/todos/revisions/output_retries/used_tokens/used_cost_micros/started_at_ms/continue_session` 带缺省值，旧检查点兼容）。

## capability.llm — `LlmProvider`

```rust
pub trait LlmProvider: Send + Sync {
    fn name(&self) -> &str;
    fn complete(&self, ctx: &CallCtx, req: &LlmRequest) -> Result<LlmResponse>;
    /// 是否提供真正的流式增量。
    fn streams(&self) -> bool { false }
    /// 流式调用：增量经 on_delta 发出；默认退化为非流式并一次性发出全部文本。
    fn complete_stream(&self, ctx: &CallCtx, req: &LlmRequest,
                       on_delta: &mut dyn FnMut(&str) -> Result<()>) -> Result<LlmResponse>;
}
```

- **语义**：输入组装好的消息与可见工具，返回一条 assistant 消息（纯文本或工具调用）。失败返回 `Err`，引擎按清单 fallback 处理。
- **采样参数**：`req.params` 来自 `profile.model_params`；adapter 映射到 provider 字段，不支持时忽略。
- **结构化输出**：`req.response_format` 来自 `profile.output_schema`；引擎在最终答案上按 schema 校验，失败给模型一次纠正轮，再失败 `AgentError::Structured`。
- **用量**：`resp.usage` 优先于 `resp.total_tokens`；`finish_reason`/`structured` 可选，引擎透传给 hooks 与事件。
- **内置 `echo`**：确定性回显——最后一条是工具结果则复述；输入含 "time" 且有 `clock` 工具则调它；否则回显。用于测试与降级。
- **降级**：插件实现超时/失败且 `fallback: builtin` 时回退到 `echo`；`fallback: fail` 直接报错。
- **Java**：`spi/LlmProvider`（`complete` 两个重载 + `streaming()`，流式经 `DeltaEmitter`）。

## capability.tools — `Tool`

```rust
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn invoke(&self, ctx: &CallCtx, args: &Value) -> Result<ToolResult>;
}
```

- **语义**：多实现槽位，内置与各插件的工具并存，名字不能冲突（`delegate` 为引擎保留）。`invoke` 可能被并发调用（同一步的只读工具并行）；错误应转成 `ToolResult::error` 而不是中断运行。`tools.builtin` 字段仅用于能力声明/校验——内置工具按环境变量与清单配置自动注册，不做“只选一个”的筛选。
- **内置工具**：`clock`（时间）、`read_reference`（溢盘取回）、`todo_write`（规划待办）、`file_read`/`file_edit`/`file_write`（文件三件套）、`team_note_write`/`team_note_read`（团队笔记）、`tool_detail`（索引模式取详情）；按环境变量可选注册 `retrieval_add`/`retrieval_search`、`memory_write`/`memory_read`、`skill_load`、`git_status`/`git_diff`/`git_commit`/`code_search`。
- **内置 `mcp`**：`builtin = "mcp"` + `config = { command, args, default_side_effect?, side_effects? }` 启动 MCP stdio server 并注册其发现的工具；HTTP 模式用 `config.url`（Streamable HTTP 2025-03-26，JSON/SSE 响应，`bearer_token_env` 鉴权，非回环强制 HTTPS），与 `command` 二选一。副作用默认 `write`，可按工具名覆盖。
- **Java**：`spi/Tool`；握手时按 `spec()` 生成工具清单。

## capability.context — `ContextAssembler`

```rust
pub struct Assembled { pub messages: Vec<Message>,
                       pub trimmed_tool_results: usize, pub dropped_messages: usize }

pub trait ContextAssembler: Send + Sync {
    fn assemble(&self, system: Option<&str>, history: &[Message],
                memory_notes: &[String], budget_chars: usize) -> Assembled;
    // 默认转调 assemble；远端增量历史用 ctx.run_id 维护每 run 基准线。
    fn assemble_with_ctx(&self, ctx: &CallCtx, system: Option<&str>, history: &[Message],
                         memory_notes: &[String], budget_chars: usize) -> Assembled;
}
```

- **语义**：把 profile 的 system prompt（可空）、消息历史与记忆笔记组装成发给模型的消息序列。第一条必须是 system 消息。`budget_chars` 由引擎按 `limits.context_budget` 每次传入（0 = `usize::MAX`）；触发压缩时引擎发布 `context_compressed` 事件。
- **内置 `budget`（默认）**：两级压缩——先截断最旧的工具结果为占位符，仍超再用滚动窗口丢弃最旧消息（窗口起点永远落在 user/assistant 上，工具结果不悬空）；system 与最新消息优先保留，前缀稳定利于提示缓存。
- **内置 `simple`**：不看预算，全量组装。
- **内置 `layered`**：分层管线——噪声删除 → 截断旧工具结果 → LLM 摘要 → 滚动窗口；摘要器经 `summarizer` 选项选择：`echo`（默认，抽取首行的确定性占位）或 `llm`（经当前模型层真实摘要，输出封顶 800 字符），如 `"context": {"builtin": "layered", "summarizer": "llm"}`。
- **Java**：`spi/ContextAssembler`（经管线接通，`assemble` 带 `budgetChars`）。
- **增量历史**：远端 `context` 插件声明 `incremental_history` 时，追加式历史只发后缀 `{history_base, messages}`；SDK 用 `ctx:h*`/`llm:h*` 隔离的缓存重建全量再交给业务组装器。缓存失配回 `history_miss`，内核全量重发一次。

## capability.memory — `MemoryStore`

```rust
pub trait MemoryStore: Send + Sync {
    fn remember(&self, key: &str, value: &str) -> Result<()>;
    fn recall(&self, query: &str) -> Result<Vec<String>>;
}
```

- **语义**：长期记忆存取。更新策略（同 key 覆盖）与遗忘策略由实现负责，否则记忆变成噪声。
- **内置 `in_memory`**：进程内列表；同 key 覆盖，最多 128 条（FIFO 遗忘）；按子串匹配召回，最多 8 条，空查询返回最近 8 条。

## capability.planner — `Planner`

```rust
pub trait Planner: Send + Sync {
    fn plan(&self, goal: &str) -> Result<Vec<String>>;
}
```

- **语义**：把目标拆成步骤清单（策略）。反思评审门：profile 的 `review` 配置（critic profile + max_revisions）让引擎在答案产出后自动起 critic 子运行审查、按反馈修订（详见 protocol.md）。引擎负责机制：返回**多于一步**时作为初始待办种子化到待办板（plan-then-execute），单步（如 noop）不产生噪声；之后模型经内置 `todo_write` 工具自我维护/重规划——当前计划每次模型调用前注入 system 提示，随检查点保存（挂起/恢复不丢），变更发布 `todo_updated` 事件。
- **内置 `noop`**：目标即唯一一步（不种子化）。

## policy.permission — `PermissionPolicy`

```rust
pub trait PermissionPolicy: Send + Sync {
    fn check(&self, ctx: &CallCtx, spec: &ToolSpec, args: &Value) -> Decision; // Allow | Ask | Deny
}
```

- **语义**：规则的内容由实现决定；执行点在引擎的 guard——调用前必须检查、拒绝必须生效、`Ask` 在根运行上挂起等审批（子运行按拒绝处理）。引擎的 guard 是第一道闸，不是唯一一道。
- **RBAC**：主体角色经 `CallCtx.roles` 携带（profile 指派 ∪ run 请求声明，随检查点保存并沿 delegate 运行树传播）。
- **内置 `read_only`**：读放行、写询问、危险拒绝（与角色无关的兜底）。
- **内置 `rbac`**：按清单顶层 `roles` 角色表裁决——条目为工具名、副作用等级（`read`/`write`/`dangerous`）或 `*`；特异性显式名 > 等级 > 通配，同级取最严（deny > ask > allow），无规则默认拒绝；被 Deny 的工具对模型隐藏。

## policy.hooks — `Hook`

```rust
pub trait Hook: Send + Sync {
    fn name(&self) -> &str;
    fn before_tool(&self, ctx: &CallCtx, call: &ToolCall) -> Result<()>; // Err 即拦截
    fn after_tool(&self, ctx: &CallCtx, call: &ToolCall, result: &ToolResult);
}
```

- **语义**：多实现槽位。`before_tool` 在权限检查之后、执行之前按调用顺序同步执行（审批顺序确定）；`after_tool` 在结果写回前执行。
- **内置 `logging`**：把每次调用前后写到 stderr。

## policy.guardrails — `Guardrail`

```rust
pub enum GuardrailStage { Input, LlmOutput, ToolArgs, ToolResult }

pub enum GuardrailVerdict { Allow, Block { reason: String } }

pub trait Guardrail: Send + Sync {
    fn name(&self) -> &str;
    fn check(&self, ctx: &CallCtx, stage: GuardrailStage, payload: &Value) -> Result<GuardrailVerdict>;
}
```

- 与 hooks 的区别：**fail-closed**（检查错误/超时/未知返回一律拒绝）、多实现**并行**（一个拒绝即拒绝）。
- 阶段与 payload：`input {input}`、`llm_output {text, tool_calls}`、`tool_args {tool, arguments}`、
  `tool_result {tool, content, is_error}`。input 拒绝 → run 不启动；llm_output 拒绝 → run Failed；
  tool_args/tool_result 拒绝 → 该工具调用返回错误结果，run 继续。
- **内置 `rules`**：`deny_substrings`（大小写不敏感子串）、`deny_tools`（工具名）、
  `max_input_chars` / `max_output_chars`（llm_output 与 tool_result）、`stages`（默认全阶段）。
  空配置不注册（零开销）；PII/模型分类等复杂策略用 `guardrails` 槽位扩展。

## policy.tracer — `Tracer`

```rust
pub trait Tracer: Send + Sync {
    fn span(&self, ctx: &CallCtx, name: &str, detail: &str);
}
```

- **内置 `stderr`**：`[trace <epoch_ms> <trace_id> run <run_id>] name: detail`。
- **远端 `tracer` 扩展**：`span` 只入有界异步队列（`AGENT_KIT_TRACER_QUEUE`，缺省 1024），后台线程串行调用插件；队列满丢最新并累加 `agent_kit_tracer_dropped_total`，调用失败 fail-open。慢观测插件不会阻塞模型/工具主链路。
- **内置 `otlp`**：OpenTelemetry OTLP/HTTP JSON 导出（`POST /v1/traces`），后台批量、非阻塞，队列满丢弃并告警一次。选择方式：`builtin = "otlp"`，或设置 `OTEL_EXPORTER_OTLP_ENDPOINT`（默认 `http://127.0.0.1:4318`）后自动启用；`OTEL_SERVICE_NAME`（默认 `agent-kit`）、`OTEL_EXPORTER_OTLP_HEADERS`（`k=v,k2=v2`）可选。仅支持 `http://`——HTTPS 由本地 Collector 终止（sidecar 部署）；导出失败只告警，不影响运行。span 带 `agent_kit.*` 属性，llm/tool 额外映射 `gen_ai.operation.name`/`gen_ai.provider.name`/`gen_ai.tool.name`（能解析时）。

## policy.evals — `Evaluator`

```rust
pub trait Evaluator: Send + Sync {
    fn evaluate(&self, expected: &str, actual: &str) -> EvalReport; // { passed, detail }
}
```

- **内置 `contains`**：规则判分，期望值支持操作前缀——`文本`/`contains:文本`（包含）、`exact:文本`（相等，忽略首尾空白）、`starts:文本`、`ends:文本`；未知前缀按字面 contains 处理。CLI 的 `--expect` 用它判分。

## foundation.state_store — `StateStore`

```rust
pub trait StateStore: Send + Sync {
    fn save_run(&self, state: &RunState) -> Result<()>;
    fn load_run(&self, run_id: &str) -> Result<Option<RunState>>;
    fn save_scratch(&self, session_id: &str, scratch: &BTreeMap<String, Value>) -> Result<()>;
    fn load_scratch(&self, session_id: &str) -> Result<BTreeMap<String, Value>>;
    // 跨 run 会话历史；默认不支持（save 返回明确错误，continue_session 请求 fail-closed）
    fn load_session(&self, session_id: &str) -> Result<Option<SessionSnapshot>> { Ok(None) }
    fn save_session(&self, session: &SessionSnapshot) -> Result<()> { /* unsupported */ }
}
```

- **语义**：状态归引擎，这里只管存取。草稿区受引擎限制（每命名空间 64 KiB、每会话 32 个）。`SessionSnapshot` 是跨 run 的完整消息历史，由 `continue_session=true` 的根 run 加载并在成功结束后整体写回；版本号用于后续乐观并发/分叉。
- **内置 `in_memory`**：进程内，只保留每个运行的最新检查点；重启即丢失（默认）。同时支持进程内会话快照。
- **内置 `file`**：**消息级增量追加**——消息按 (run, 下标) 在 `messages.jsonl` 只写一次，每次迁移在 `runs.jsonl` 追加一条轻量状态行（引用消息而非内联），每步写入量 O(新增消息) 而非 O(全部历史)；加载时重放日志重建。草稿区每会话一个 JSON 文件；会话快照在 `sessions/<id>.json`（临时文件 + rename）；基座重启后仍能 load/resume。
- **内置 `sqlite`**：SQLite（WAL + 事务）持久化；事件总线逐事件落盘（`attribute`/`inspect` 的数据源）、blob GC 扫活跃引用、会话快照存 `sessions` 表；装配时保留直引供后端特定能力使用。
- **扩展示例 `PostgreSQL`**：JSONB 整值覆盖写（检查点/草稿区），见 [pg-state-store 指南](../guides/pg-state-store.md)——内核零改动零依赖，事件日志/run_index 仍在内核侧本地 sqlite。

## foundation.sandbox — `Sandbox`

```rust
pub trait Sandbox: Send + Sync {
    fn exec(&self, command: &str) -> Result<ExecOutput>; // { stdout, stderr, exit_code }
}
```

- **内置 `deny`**：拒绝一切执行（默认）。在接真正的容器沙箱前，这是唯一安全的默认值。
- **内置 `local`**：`sh -c` 本机执行，带超时（`AGENT_KIT_SANDBOX_TIMEOUT_MS`，默认 10 秒，超时杀进程）与输出上限（64 KiB/流）。**不是隔离沙箱**——没有文件系统/网络隔离，仅限本机开发跑可信命令。

## 接入层 — `Frontend`（非槽位）

```rust
pub trait Frontend: Send + Sync {
    fn name(&self) -> &str;
    fn attach(&self, source: &dyn EventSource);       // 订阅事件流
    fn approve(&self, req: &ApprovalRequest) -> Approval; // Granted | Denied | Pending
}
```

| 实现 | 用途 | 审批行为 |
| --- | --- | --- |
| `ControlFrontend` | 基座 serve 模式（控制连接） | 返回 Pending → 运行挂起，入口用恢复令牌回复 |
| `PromptFrontend` | CLI `run` 命令（默认） | 终端上问 y/n；stdin 不是终端时拒绝 |
| `CliFrontend` | 脚本与测试 | 一律拒绝（非交互） |

事件流（`Event`）类型：`run_started`、`llm_delta`、`llm_responded`、`tool_started`、`tool_finished`、`run_suspended`、`run_resumed`、`run_finished`、`run_failed`；每个事件带 `run_id`。

## 内置实例选择与降级策略

- **选择**：manifest 的 `layers.<layer>.<module>.builtin` 指定内置实现名（如 `"context": {"builtin": "budget"}`），缺省取槽位表第一个。装配在 `engine/registry/assemble.rs`。
- **降级**：扩展插件未连上时——`required: true` 或 `fallback: "fail"` → 启动失败；否则用该槽位的内置实现（默认 `fallback: "builtin"`）继续跑。llm 的降级发生在运行中：远程调用失败即回退，不中断任务。
- **环境变量**：

| 变量 | 作用 | 默认 |
| --- | --- | --- |
| `AGENT_KIT_CONTEXT_BUDGET` | `budget` 上下文组装器的字符预算 | 24000 |
| `AGENT_KIT_STATE_DIR` | `file` 状态后端的目录 | `./.agent-kit-state` |
| `AGENT_KIT_SANDBOX_TIMEOUT_MS` | `local` 沙箱的执行超时 | 10000 |
| `AGENT_KIT_STATE_DIR` | `file` 状态后端与大结果 blobs 的根目录 | `./.agent-kit-state` |

引擎侧新增的可配限制（manifest `limits`）：`context_budget`（字符，默认 24000，0 不限）、`result_ref_bytes`（默认 65536，0 关闭溢盘）、`parallel_tools`（默认 4，只读工具与 delegate 的并行上限）。管线能力 `incremental_history`：llm 请求按基准 id + 后缀增量发送，SDK 侧缓存透明重建（见 protocol.md）。事件总线为有界队列：慢订阅者满队丢新事件，发布永不阻塞；`mark()/since(seq)` 提供单调序号取增量事件，`oldest_seq()` 暴露环绕水位（控制连接在区间被环绕丢弃时打印告警）。

## 各语言 SDK 对照

| Rust 契约 | Java SPI | 管线 |
| --- | --- | --- |
| `LlmProvider` | `com.agentkit.sdk.spi.LlmProvider`（`@Slot(name="llm", mode=REPLACE)`） | ✅ |
| `Tool` | `spi.Tool`（`@Slot(name="tools", mode=ADD)`） | ✅ |
| `ContextAssembler` | `spi.ContextAssembler` | ✅ |
| `MemoryStore` | `spi.MemoryStore` | ✅ |
| `PermissionPolicy` | `spi.PermissionPolicy` | ✅ |
| `Hook` | `spi.Hook` | ✅ |
| `Tracer` | `spi.Tracer` | ✅ |
| `Evaluator` | `spi.Evaluator` | ✅ |
| `StateStore` | `spi.StateStore` | ✅ |
| `Sandbox` | `spi.Sandbox` | ✅ |
| — | `spi.Planner` | ✅ |

Python（`sdk-python/agentkit/`，仅标准库）与 TypeScript（`sdk-typescript/src/`，零运行时依赖）的 SDK 与 Java 侧一一对应：
`protocol`（帧与 Envelope）、`models/model`（共享数据模型）、`spi`（抽象接口，含流式 DeltaEmitter 与取消状态 CallContext）、
`runtime`（PluginRuntime：握手能力协商、多路复用、取消、流式）、`entry`（AgentKit 入口 + ControlClient）。
三个语言的入口都能拉起基座、注册扩展、下发任务、处理挂起与草稿区（见 `scripts/e2e.sh` 的 9/10 两个场景）。

共享模型在 `com.agentkit.sdk.model` 下逐类对应（`Message`、`ToolCall`、`ToolSpec`、`ToolResult`、`LlmRequest`、`LlmResponse`、`CallContext`、`Checkpoint`、`Role`、`SideEffect`）；`CallContext` 额外携带取消状态（`cancelled()` / `checkCancelled()`），对应内核超时后的 cancel 帧。

## 版本与兼容

- 契约可以独立版本化；以后从契约生成 Java SDK 接口，减少手写漂移。
- 线上协议只做向后兼容的新增字段；接收方忽略未知字段。破坏性变更提升 `protocol_version`。
