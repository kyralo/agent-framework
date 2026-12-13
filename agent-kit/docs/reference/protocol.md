# 消息管线协议 v1

Rust 基座与对外扩展层（各语言 SDK）之间的通信约定。协议自有、公开、带 schema 化的数据模型；各语言 SDK 依此实现。

## 进程模型与启动流程

入口进程（如 Java）是应用的启动入口，Rust 基座是它拉起的子进程：

1. 入口生成随机口令，以环境变量 `AGENT_KIT_TOKEN` 交给基座，执行：
   `agent-kit serve --manifest <path> --listen 127.0.0.1:0 --exit-on-stdin-eof`
2. 基座监听后在 **stdout 打印一行** `AGENT_KIT_READY <host:port>`；其余日志全部走 stderr。
3. 入口先以 `role = "plugin"` 连入并握手（提供扩展实现），再以 `role = "control"` 连入（下发任务）。
4. 基座在控制连接握手时等待清单里声明的插件到齐，装配运行时，再回 `hello_ack`。
5. 退出：入口发 `agent.shutdown`，或关闭控制连接，或进程消失（stdin 管道关闭），基座都会退出。

## 传输与帧

- TCP，基座监听（`serve` 的 `--listen`，缺省取 `manifest.toml` 的 `pipeline.listen`），入口与插件主动连接。
- 每帧 = 4 字节大端无符号长度 + UTF-8 JSON（`Envelope`）。单帧上限 16 MiB。
- 对端在帧边界关闭连接视为正常结束；帧中途断开是错误。

## Envelope

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `v` | int | 帧格式版本，当前 `1` |
| `id` | string | 请求 id；响应与增量事件原样带回 |
| `kind` | string | `hello` / `hello_ack` / `request` / `response` / `event` / `cancel` / `ping` / `pong` |
| `slot` | string | 槽位名，与 manifest 的模块名一致（`llm`、`tools`） |
| `method` | string | 槽位上的方法（`complete`、`invoke`）；event 帧上是事件名（`llm.delta`） |
| `trace_id` | string | 跨进程透传的追踪 id |
| `payload` | object | 方法入参/出参 |
| `error` | `{code, message}` | 仅响应使用；存在即失败 |
| `deadline_ms` | long | 请求的绝对截止时间（Unix 纪元毫秒），内核按调用类型设置；缺省表示不限制 |
| `seq` | long | 仅 `event` 帧：事件总线单调序号。客户端断线重连后按它去重/补发；旧客户端忽略 |

## 握手与能力协商

1. 连接后发 `hello`。`role` 缺省为 `plugin`；设置了启动口令时，所有角色都必须带 `token`：

   ```json
   { "protocol": 1, "role": "plugin", "token": "<启动口令>", "plugin": "java-demo", "version": "0.1.0",
     "capabilities": { "multiplex": true, "cancel": true, "streaming": true, "heartbeat": true },
     "max_in_flight": 16,
     "implements": [
       { "slot": "llm",   "mode": "replace" },
       { "slot": "tools", "mode": "add", "tools": [ { "name": "greet", "parameters": {"type":"object"} } ] } ] }
   ```

   `capabilities` 与 `max_in_flight` 可省略，表示旧插件：内核对它保持串行（同一时刻一个在途请求）、不发取消帧、不走流式。声明 `multiplex` 后 `max_in_flight`（缺省 1，0 视为 1）是内核对该插件的并发上限。拆分读/写端的能力决定驱动方式：普通 TCP 克隆 socket；Unix 上的 TLS 连接由 split I/O driver（`poll` + rustls 读写分端）支撑多路复用；无法拆分的流（Boxed/非 Unix TLS）退回**串行模式**——`multiplex` 降级为 1，调用超时会关闭连接。

   - `multiplex`：同连接多个在途请求。
   - `cancel`：支持 cancel 帧（内核超时后请求插件放弃执行）。
   - `streaming`：模型层支持 `llm.delta` 流式增量事件。
   - `incremental_history`：模型层请求支持增量历史传输（见下）。
   - `heartbeat`：支持 `ping`/`pong` 心跳（内核按 `AGENT_KIT_HEARTBEAT_MS` 探测，插件回同 id 的 pong）。旧插件不声明即不参与，不会被误杀。

2. 内核逐个槽位校验，通过的才放行，其余带原因拒绝：

   - 槽位存在，且管线已接通（`wired`）
   - 槽位在 manifest 中启用
   - manifest 中为该槽位注册了**同名插件、同模式**的扩展
   - `protocol` 与 manifest 的 `protocol_version` 一致

3. 基座回 `hello_ack`：`{ "accepted": [{slot, mode}], "rejected": [{slot, reason}], "capabilities": {...}, "max_in_flight": N }`。内核支持全部能力，回显即协商结果。没有任何被接受的槽位时，内核关闭连接。

口令不符、未知 `role`：回 `hello_ack`，其中 `error` 字段给出原因，随后关闭连接。

## 控制连接（`role = "control"`）

`hello` 只需 `protocol`、`role`、`token`，可选 `session_id`。`protocol` 必须与清单的 `protocol_version` 一致，否则回 `error` 并关闭（与插件连接同一门禁）。成功的 `hello_ack` 不含 `error`；清单要求的插件缺失等装配失败会带 `error`。回执带 `session_id`、`resumable` 与 `server: { version, protocol, features }`，入口据此判断能否重连。之后入口在这条连接上发请求（slot 均为 `agent`）；拆分连接上 `run`/`resume` 并发执行，串行流上顺序执行：

| method | 请求 payload | 响应 payload |
| --- | --- | --- |
| `run` | `{ input, profile?, session_id?, roles?, continue_session? }` | 运行结果（见下）。`continue_session=true` 时先加载该 session 的历史消息，成功后把本轮完整历史写回；需 `state_store` 实现会话快照 |
| `resume` | `{ resume_token, approve }` | 运行结果 |
| `status` | 无 | `{ status: "ready"/"draining", in_flight, events_total, uptime_secs, version }`（健康检查 / readiness 探针） |
| `list_runs` | 无 | `{ runs: [{ run_id, profile, depth, parent_run_id, session_id, status: "running"/"suspended", steps, started_at_ms }] }`——本基座进程内全部活跃运行（多 Agent 寻址入口） |
| `cancel` | `{ run_id }` | `{ cancelled: bool, run_id }`——协作式取消：下一步边界检查生效；已开始的工具调用不中断 |
| `attach` | `{ request_id?, run_id?, last_event_seq? }` | `{ request_id, run_id, status, events, truncated, result, error }`——断线重连后补发结果/事件；非阻塞，运行中返回 `status: "running"` |
| `scratch_put` | `{ session_id, namespace, value }` | `{}` |
| `scratch_get` | `{ session_id, namespace }` | `{ value }`，不存在为 `null` |
| `shutdown` | 无 | `{}`，随后基座退出 |

**运行结果**：`{ run_id, session_id, status, answer, steps, events, resume_token, suspended_reason }`

- `status`：`finished`、`suspended`、`failed`；挂起时 `answer` 为 `null`，`resume_token` 有值，令牌只能用一次。
- `events`：这一次调用期间发布的事件，含子运行。每个事件带 `run_id`；`run_started` 另带 `parent_run_id`、`session_id`、`profile`。类型（15 种）：`run_started`、`llm_delta`、`context_compressed`、`todo_updated`、`review_looped`、`eval_completed`、`delegate_started`、`llm_usage`、`llm_responded`、`tool_started`、`tool_finished`、`run_suspended`、`run_resumed`、`run_finished`、`run_failed`。
- **实时事件推送**：run/resume 期间产生的每个事件会作为 `event` 帧（`id` 为空，`payload` 即事件本身，`seq` 为总线序号）立即写到控制连接——入口在等待响应期间就能看到 `llm_delta` 等增量。旧入口按 id 匹配响应、跳过事件帧即可，完全向后兼容；响应的 `events` 字段仍带完整集合。
- `llm_delta`：模型输出的流式增量（带 `step` 与 `text`）。非流式的模型层也会发一条完整文本，前端订阅同一种事件即可。**启用 guardrails 或结构化输出时增量会先缓冲**，`llm_output` 检查/JSON Schema 校验通过后才放行——被拦截或无效的内容不会先到前端（代价是首 token 延迟）。
- `llm_usage`：`{ run_id, step, total_tokens, duration_ms, prompt_tokens, completion_tokens, cached_tokens, cost_micros }`；旧事件日志缺省新字段为 0。`cost_micros` 按 `profile.pricing` 计算，未配置计价为 0。
- `run` 的 `profile` 缺省为 `default`；`session_id` 缺省为新会话，给定则接入已有会话（共享草稿区）。
- **会话历史**：`continue_session=true` 时，启动先加载该 session 的 `SessionSnapshot.messages`，追加本轮 input；成功结束把本轮完整 messages 写回。v1 不加载上一轮检查点/预算，也不做并发会话锁或分叉；`state_store` 未实现会话快照时该请求 fail-closed（明确报错，不静默丢历史）。

**断线重连与请求幂等**：

- hello 带 `session_id` 的入口进入可恢复模式；`hello_ack` 回 `resumable: true` 与 `server: { version, protocol, features }`。旧入口不带 `session_id`，基座保持旧语义：控制连接断开即退出。
- 客户端重连后，用**原 `Envelope.id` + 原 payload** 重放 `run`/`resume`。内核按请求 id 记录 payload 哈希：相同则返回原结果（运行中则等待），不同则拒绝 `duplicate_request`。请求表上限 256 条，只淘汰已完成条目。
- 新请求的响应只回请求到达时的那一代连接；断线后不误发给新连接。重放请求的响应发当前连接。
- `agent.attach`：`{ request_id?, run_id?, last_event_seq? }` → `{ request_id, run_id, status, events, truncated, result, error }`。非阻塞：运行中返回 `status: "running"`（只给 `request_id` 时 `run_id` 可能为空，可从 `run_started` 事件取）；`events` 按运行树（root + delegate 子运行）过滤并补发 `last_event_seq`（含）起的事件，客户端按 `seq` 去重；历史已环绕时 `truncated: true`，以最终 `events` 为准。未知 id 返回 `not_found`。
- 宽限期：`AGENT_KIT_CONTROL_GRACE_MS`（缺省 30000，0 = 关闭）。可恢复会话断开后，**在途运行会钉住基座直到运行结束**（宽限不是运行超时）；运行结束后结果进缓存，再按宽限等待客户端重连取回。无待取回工作时立即退出。

**错误**（响应的 `error.code`）：`bad_request`、`run_failed`（含预算耗尽、模型出错、未知 profile）、`resume_failed`（令牌无效或运行不在挂起状态）、`scratch_limit`（超出 64 KiB 或 32 个命名空间）、`scratch_failed`、`duplicate_request`（同一请求 id 不同 payload）、`too_many_requests`（请求表满且无已完成条目可淘汰）、`request_timeout`（重放等待原运行超时）、`not_found`（attach 的 request_id/run_id 未知）、`unsupported`。

**挂起**：运行中遇到需要审批的工具调用（权限策略返回"询问"）时，控制连接上的运行挂起，已完成的工具调用不会重复执行；`resume` 带 `approve: true` 则执行该工具并继续，`false` 则该次调用以"未获批准"收场并继续。子运行不能挂起，里面需要审批的调用按拒绝处理。

**运行描述与预算**：`profile` 在清单的 `profiles` 里定义（系统提示、工具白名单、步数上限、`model_params`、`output_schema`、`pricing`）；整棵运行树共享 `limits.total_steps` / `max_tokens_per_run` / `max_cost_usd_per_run`，子运行深度不超过 `limits.max_depth`。模型可以调用引擎内置的 `delegate` 工具（`{ profile, input }`）起一个子运行，只拿回最终答案。
**预算扣减**：每次 LLM 响应后按 `usage` 扣减 token 与成本（成本按 `profile.pricing` 计算，微美元）；步数在进入下一次模型调用前扣减。任一维度归零后，下一步骤边界停止（取消/步数/token/成本/时限同一检查点）。

## 已接通的方法（plugin 连接，基座 → 插件）

| 槽位 | 模式 | 方法 | 请求 payload | 响应 payload |
| --- | --- | --- | --- | --- |
| `llm` | replace | `complete` | `{ messages: [Message], tools: [ToolSpec], status_bar?: string, params?: ModelParams, response_format?: ResponseFormat }` | `{ message: Message, total_tokens?: int, usage?: Usage, finish_reason?: string, structured?: JSON }` |
| `tools` | add | `invoke` | `{ name, arguments, run_id, idempotency_key, roles }` | `{ content, is_error }` |
| `permission` | replace | `check` | `{ tool, side_effect, args, roles, run_id }` | `{ decision: "allow"/"ask"/"deny", reason? }` |
| `hooks` | intercept | `on_run` | `{ event:"run", phase, input?, status?, steps?, answer_preview?, run_id }` | `{ intercept? }` 或 `{ ok: true }` |
| `hooks` | intercept | `on_llm` | `{ event:"llm", phase, messages, tools, params?, response_format?, response_preview?, run_id }` | `{ intercept? }` / `{ messages, tools?, status_bar?, params?, response_format? }`(改写) / `{ ok: true }` |
| `hooks` | intercept | `on_tool` | `{ phase, tool, arguments?, call_id, content_preview?, is_error?, run_id }` | `{ intercept? }` 或 `{ ok: true }` |
| `hooks` | intercept | `on_context` | `{ event:"context", phase:"before", messages, tools, status_bar, params?, response_format?, run_id }` | `{ messages, tools?, status_bar?, params?, response_format? }`(整体替换) / `{ intercept? }` / `{ ok: true }` |
| `hooks` | intercept | `on_memory_write` | `{ event:"memory", phase:"write", source:"model"/"engine"/"experience", key, value, run_id }` | `{ intercept? }` 或 `{ ok: true }` |
| `hooks` | intercept | `on_memory_read` | `{ event:"memory", phase:"read", query, results, run_id }` | `{ results }`(整体替换) 或忽略 |
| `hooks` | intercept | `on_suspend` / `on_resume` | `{ event:"suspension", phase, reason?/approved?, run_id }` | 忽略(仅通知) |
| `context` | replace | `assemble` | `{ system: string\|null, messages: [Message], memory_notes: [string], budget_chars: int, task_query?, history_base? }`（`history_base` 仅在插件声明 `incremental_history` 时出现） | `{ messages: [Message], trimmed_tool_results?, dropped_messages?, dropped?: [Message], pruned_noise?, summarized? }`（fail-open：失败回退**清单内置**组装器；`required: true` 时 fail-closed；`dropped` 原文由内核溢盘保全） |
| `planner` | replace | `plan` | `{ goal }` | `{ steps: [string] }`（错误透传） |
| `tracer` | replace | `span` | `{ name, detail, run_id }` | 忽略（fail-open） |
| `evals` | replace | `evaluate` | `{ expected, actual }` | `{ passed: bool, detail }`（fail-closed） |
| `memory` | replace | `remember` / `recall` | `{ key, value }` / `{ query }` | `{}` / `{ notes: [string] }`（错误透传） |
| `sandbox` | replace | `exec` | `{ command }` | `{ stdout, stderr, exit_code }`（超时/输出上限由插件侧负责） |
| `state_store` | replace | `save_run` / `load_run` | `{ state: RunState }` / `{ run_id }` | `{}` / `{ state: RunState\|null }`（错误透传；单检查点上限 8MiB，超限 fail-closed 提示切换内置后端；远端后端启用本地 sqlite 事件日志供 inspect/attribute 回放，blob GC 经本地引用日志 + TTL 执行） |
| `state_store` | replace | `save_scratch` / `load_scratch` | `{ session_id, scratch }` / `{ session_id }` | `{}` / `{ scratch: object\|null }` |

> delegate 工具的 `async = true` 变体在内核线程池外驱动子运行并返回 handle——它是引擎机制（同一棵预算树、同一事件流），不是协议层寻址；`delegate_result` 是内置查询工具。

hook 六类挂点整体 fail-open（传输故障不阻断主流程），仅 `intercept`/改写响应按上表生效；三语言 SDK 六类全部分发，本地 Rust hook 与管线扩展行为对等。

数据模型字段（`Message`、`ToolCall`、`ToolSpec`、`ToolResult`）见 `core/src/model.rs`，Java 侧在 `sdk-java/.../model/`，字段名一致（snake_case）。

## 调用语义（plugin 连接）

- **心跳**：声明 `heartbeat` 的连接由内核按间隔（`AGENT_KIT_HEARTBEAT_MS`，缺省 30000，0 关闭）发 `ping`；插件必须回同 `id` 的 `pong`（三语言 SDK 读循环内建应答）。连续两个间隔没有收到任何入站帧即判定半开并断开。心跳只在可拆分连接上启用——串行模式没有独立读线程，无法区分空闲与半开。插件也可主动发 `ping`，内核读线程会回 `pong`。
- **断线重连**：SDK 入口在插件连接断开后以指数退避（100ms → 5s）重连并重新握手；内核按插件名**原地 rebind** 既有稳定句柄，槽位持有的 `Arc<PluginConn>` 无需重装，重连后的调用自动走新连接。槽位/能力声明以首次握手为准（同一插件二进制重连；变更需重启基座）。基座进程退出或用户 `close()` 时停止重连。
- **多路复用**：内核每个插件连接有一个专门的读线程，按请求 id 分发响应；`call` 只在写帧时短暂持锁。插件声明 `multiplex` 能力后可并发处理多个在途请求，内核按 `max_in_flight` 限流；未声明则保持串行。连接断开时内核唤醒所有等待者并返回错误，晚到的响应按 id 直接丢弃。
- **超时**：引擎强制执行——工具按 `ToolSpec.timeout_ms`，模型按清单 `limits.llm_timeout_ms`。请求帧带绝对 `deadline_ms`；三语言 SDK 在 dispatch 入口检查，已过期请求直接回 `deadline_exceeded`，不开始工作（内核超时后的 `cancel` 帧仍是兜底）。
- **取消**：内核超时或放弃某个调用后，向声明了 `cancel` 能力的插件发 `cancel` 帧（`id` 为要取消的请求 id）。SDK 侧 `CallContext.cancelled()` / `checkCancelled()` 暴露取消状态；取消后晚到的响应按 id 丢弃，不再造成连接状态错位。
- **流式**：声明了 `streaming` 的模型层可在 `response` 之前发若干 `event` 帧（`id` 为所属请求 id，`method` 为 `llm.delta`）：文本 `{seq, text}`、推理 `{seq, reasoning}`、工具调用分片 `{seq, tool_call: {index, id?, name?, arguments_delta}}`；调用仍以一个完整的 `response` 收尾。未声明的模型层自动退化为"一次完整文本增量"。
- **内容块**：`Message.parts` / `ToolResult.parts` 承载 `text/image/document/audio/reasoning`；`content` 始终是文本投影，旧插件忽略 parts 仍可工作。reasoning 的 `signature` 必须在工具循环中原样回传。
- **采样参数与结构化输出**：`profile.model_params` 经请求 `params` 透传给 adapter；`profile.output_schema` 经 `response_format` 透传。引擎在**最终答案**上按 schema 校验：无效时给模型一次纠正轮（把 schema 错误与上次输出回填），再次无效则 `structured output` 失败。启用结构化输出时 `llm_delta` 先缓冲，校验通过后才放行。
- **用量明细**：adapter 回传 `usage {prompt_tokens, completion_tokens, total_tokens, cached_tokens}` 与 `finish_reason`；引擎优先使用 `usage.total_tokens`，并发布带明细的 `llm_usage` 事件（旧事件日志缺省 0）。
- **增量历史传输**（`incremental_history`）：内核为每个插件连接维护消息快照，按槽位命名空间（`llm:<plugin>` / `ctx`）隔离基准 id。追加式增长时 `llm.complete` 与 `context.assemble` 请求只发新增后缀：`{ "history_base": {"id": "<基准线id>", "count": <基准条数>}, "messages": [仅新增…] }`；定义性全量发送同样带 `history_base`（`count == messages.length`），SDK 据此建缓存并透明重建全量交给业务模型层。前缀不再匹配（上下文被压缩改写、换运行）时内核自动开新基准线全量重发；SDK 缓存未命中回错误码 `history_miss`，内核全量重发一次。`context.assemble` 的 `history_base` 只在运行时带 `run_id` 的内部路径出现；直接调用组装器（无 run_id）保持全量。
- **并行工具**：同一步的多个工具调用，权限检查与 hooks 的前置阶段按顺序执行（审批顺序确定）；副作用为只读的工具按 `limits.parallel_tools`（缺省 4）并行执行；写类工具与引擎内置的 `delegate` 串行，且作为批次边界。结果一律按调用顺序写回历史。
- **大结果传引用**：工具结果超过 `limits.result_ref_bytes`（缺省 64 KiB，0 关闭）时，内核把内容溢盘到 `<AGENT_KIT_STATE_DIR>/blobs/`，历史里只留摘要与引用 id，并注册内置的 `read_reference` 工具（只读）供模型按需读取；`ToolResult` 增加可选 `reference` 字段（id/size/checksum/kind）。落盘失败保留原文（fail-open）。
- **上下文预算**：组装接口带 `limits.context_budget`（字符，缺省 24000，0 不限）；超限依次裁剪旧工具结果、滚动窗口，并发布 `context_compressed` 事件（trimmed/dropped 计数）。
- **反思（评审门）**：profile 声明 `"review": {"critic": "<profile名>", "max_revisions": N}` 时，答案先经 critic profile 的子运行审查（批评标准写在 critic 的系统提示里——策略）；critic 回答以 `PASS` 开头即通过，否则全文作为反馈回填、回到模型修订，次数由 `max_revisions` 硬顶（且每次修订消耗运行树的共享步数预算）。每轮发布 `review_looped` 事件（revision + passed）。
- **多智能体（共享黑板）**：内置 `team_note_write` / `team_note_read` 工具，按 session 隔离、同一会话的所有运行（含 delegate 子运行）互相可见——协作的共享记忆；存储复用会话草稿区，受其 64 KiB 上限约束。
- **规划（待办板）**：引擎内置 `todo_write` 工具（只读副作用，按 run 隔离）让模型自我规划/重规划；当前计划在每次模型调用前注入 system 提示（`## Current plan` 复选框列表）；Planner 槽位的任务分解结果（多于一步时）作为初始待办种子化（plan-then-execute）；待办随检查点保存，挂起/恢复后计划不丢；变更发布 `todo_updated` 事件（pending/in_progress/done 计数）。
- **RBAC（角色权限）**：清单顶层 `roles` 声明角色表（每个角色 allow/ask/deny 三个清单，条目为工具名、副作用等级 `read`/`write`/`dangerous` 或通配 `*`）；`profile.roles` 指派角色，`run` 请求的 `roles` 声明主体角色（两者取并集，随检查点保存并沿 delegate 运行树传播）。清单选 `policy.permission` 的内置 `rbac` 后按此表裁决：显式工具名 > 副作用等级 > 通配，同级取最严（deny > ask > allow），无规则默认拒绝；被 Deny 的工具不会出现在发给模型的工具清单里。工具调用的 payload 带 `roles` 数组供扩展自行校验（扩展侧校验不可省，引擎只是第一道闸）。
- **失败语义**：`idempotency_key` = `run_id:调用 id`，有副作用的工具用它去重；`llm` 失败按 manifest 的 `fallback` 回退内置实现或报错；`tools` 的错误转成错误结果回给模型。
- **控制连接重连（v1 已落地）**：hello 带 `session_id` 的入口进入可恢复模式。控制连接断开后基座进入宽限期（`AGENT_KIT_CONTROL_GRACE_MS`，缺省 30s；0 = 关闭），期间 Runtime/运行树继续执行；入口用同一 `session_id` 重连，并以**原 `Envelope.id` + 原 payload** 重放 `run`/`resume`，内核按请求幂等表返回原结果（运行中则等待）。不同 payload 复用同一 id 返回 `duplicate_request`。非可恢复入口（无 `session_id`）保持旧语义：控制连接断开即基座退出。事件帧新增可选 `seq`（总线单调序号），`agent.attach` 可按 `last_event_seq` 补发；`truncated=true` 表示历史已环绕，需以最终 `events` 为准。控制面并发在普通 TCP 与 Unix TLS 上生效，无法拆分的流仍串行。大负载二进制编码未做（见协议演进）。

## 版本与兼容

- 只做向后兼容的新增字段；接收方必须忽略未知字段（Java SDK 已配置）。
- 破坏性变更提升 `protocol_version`，握手时不一致即拒绝。
