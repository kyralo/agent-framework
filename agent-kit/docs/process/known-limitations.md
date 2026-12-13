# 已知限制与未决项

> 诚实清单。每条标注：影响、缓解、去向（修复路线或永久边界）。
> 与 [roadmap](../planning/roadmap.md) 的区别：roadmap 是"要做"，本文是"现状如此，用前须知"。

## 运行时

| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| 取消是协作式 | 已开始的工具调用不中断 | 本地工具有硬超时；远端有 deadline | 永久边界（文档语义） |
| 启用 guardrails 或结构化输出时流式输出被缓冲 | `llm_delta` 在 `llm_output` 检查/JSON Schema 校验通过后才放行——首 token 延迟从"模型首 token"变为"完整响应 + 检查"；这是为了避免被拦截或无效内容先泄露到前端 | 低延迟场景可只启用 input/tool 阶段 guardrail，或不设 `output_schema`，或改用扩展实现的增量检查 | 安全/正确性优先的显式取舍；后续可加 `guardrails.streaming = incremental` |
| 单基座进程 | 无多机编排/水平扩展 | — | roadmap P3：跨进程 agent |
| 不提供进程内 FFI 嵌入 | 不能把 Rust 引擎作为库链进 Python/Java/TS 进程 | Rust 薄模式（`agent-kit run`）覆盖无需扩展的场景；需要扩展时走本机回环 | 永久边界（崩溃隔离/语言中立/ABI 稳定） |
| TLS 插件多路复用仅 Unix | Unix 上 TLS 连接由 split I/O driver（非阻塞 socket + `poll` + rustls 读写分端）支撑 `max_in_flight > 1`；非 Unix（Windows）没有该 driver，TLS 插件连接退回串行（multiplex 降级为 1） | Linux/macOS 生产走多路复用；Windows 走明文连接或接受串行吞吐 | 后续：跨平台 poll（mio/WSAPoll） |
| 控制面并发在无法拆分的流上仍为串行 | 普通 TCP 与 Unix TLS 控制连接支持并发 `agent.run`/`agent.resume` 与 `agent.cancel`；Boxed/非 Unix TLS 读端不可拆分，run 仍在控制循环内同步执行 | 需要并发时用普通 TCP 或 Unix TLS；预算/步数上限兜底 | 后续：跨平台 poll（mio/WSAPoll） |
| 控制连接重连依赖客户端主动重放，且无控制面心跳 | 带 `session_id` 的可恢复会话在断开后进入宽限期（缺省 30s）；在途运行会钉住基座直到结束，随后再按宽限等 SDK 重连并用原请求 id 重放 `run`/`resume` 取回结果；无 `session_id` 的旧客户端断开仍立即退出。请求结果缓存上限 256 条，基座进程重启会丢失内存中的未完成运行（可从检查点 resume）。控制面空闲半开检测仍依赖 TCP/客户端调用，没有独立心跳。多控制连接并存时实时事件只推最新连接（请求响应按连接隔离；最终 run 响应仍含完整 events） | `AGENT_KIT_CONTROL_GRACE_MS` 调宽限；SDK 指数退避重连（100ms→5s）；槽位/能力声明以首次握手为准，变更需重启基座 | 后续：控制面心跳/半开检测、跨机重连、多控制会话的事件分发 |
| Python ControlClient 的 TLS 读写共享一个 SSLSocket | 控制面并发依赖读线程与调用线程分别读/写同一个 `ssl.SSLSocket`；常规数据帧场景可用，但 TLS KeyUpdate/重协商时 OpenSSL `SSL*` 的跨线程并发安全取决于 Python/OpenSSL 实现 | 需要严格并发 + TLS 时用 Java/TS 入口，或让 Python 入口走本机明文回环 | 后续：Python 侧拆分 TLS 读写或用独立连接 |
| 委派恢复/收件箱跨重启依赖持久化 state_store | `in_memory` 后端重启即失（委派条目、草稿区、run_index） | 清单选 file/sqlite/远端后端 | 随跨进程 agent 再评估 |
| 会话快照 v1 是整体覆盖写 | 每轮成功结束把完整 messages 写回（O(历史) 写放大）；同一 session 并发 `continue_session` run 无锁，后写者覆盖；无 fork/time travel | 长会话后续做消息级增量与会话锁；并发场景由应用串行化 | 后续版本（v2）；自定义 state_store 需实现 `load_session/save_session`，否则 `continue_session` fail-closed |
| 会话历史与检查点同体 | `RunState.messages` 包含加载的完整会话历史——长会话的每个检查点都会变大（上下文压缩只作用于发给模型的视图，不缩减落盘状态） | 短/中会话可接受；长会话等待消息级检查点增量或会话游标 | 设计取舍；与 v2 会话增量一起解决 |
| 结构化输出是"校验 + 一次纠正"，不是 provider 级约束 | OpenAI 适配器映射 `json_schema`（strict）；Anthropic 走 schema 指令、Gemini 走 `responseSchema`——最终仍由引擎校验，超预算即失败 | 对强约束场景优先用 OpenAI 兼容端点；或把 `output_schema` 做得更宽 | 设计取舍：跨 provider 统一语义；后续可加更多 provider 原生能力 |
| 输出 schema 校验是 JSON Schema 子集 | 支持 type/required/properties/enum/const/items/min/max/anyOf/oneOf/allOf/additionalProperties；`$ref`/`pattern`/`format` 等未实现，按"不约束"处理 | 复杂 schema 用工具参数或自定义 evaluator 兜底 | 后续按需扩展；宁可放行交给业务校验，也不误拒 |
| token/成本预算是"事后扣减、步边界停止" | 单次调用可能把预算打到负数（饱和为 0）；若该次调用直接产出最终答案，run 会在超预算的情况下成功结束（无法在调用前预知用量） | 把 `max_tokens_per_run` 留出单次调用余量；或按步数/时限兜底 | 永久边界（LLM 用量不可预知）；如需硬截断接 provider max_tokens |
| 成本预算需要 `profile.pricing` | 未配置计价表时成本按 0 计，`max_cost_usd_per_run` 实际不生效 | 为每个 profile 配置 input/output/cached 单价；成本以微美元避免浮点累计误差 | 设计取舍（不同模型/合同价差异大） |
| 多模态内容块按 base64 内联进消息/检查点 | 大图片/文档会放大检查点、会话快照和管线帧；上下文预算按固定字符估算（图片 4000、文档 8000），不是真实 token | 控制单块大小；大文件先落盘/经工具按需读取；生产长会话等待内容块外置为 blob 引用 | 后续版本：parts 外置 + 引用 |
| 多模态 provider 覆盖不均 | OpenAI 兼容适配器支持图片输入；Anthropic 支持 image/document/thinking；Gemini 支持 inlineData/thought，但 tool result 内嵌图片等能力因 provider 而异，不保证所有组合可用 | 以目标 provider 文档为准；跨 provider 场景用文本摘要兜底 | 永久边界（provider 能力差异） |
| 上下文压缩可能丢弃媒体 | 超预算时旧工具结果被截断并清空 parts；滚动窗口丢弃整条消息（含媒体） | 需要保留的图片/文档用工具按需重新读取；或提高 `context_budget` | 设计取舍（媒体按固定权重参与预算） |
| 异步子运行不能追加 token/成本预算 | `budget_grant` 只授予步数；token/成本是整棵树共享的硬顶，只能消耗不能转授 | 父运行在委派前预留足够 token/成本预算 | 需求触发：若需要子预算再协商，扩展 `budget_grant` |
| 模型采样参数按 provider 尽力映射 | 不支持的字段被 adapter 忽略（如 Anthropic 无 `parallel_tool_calls`）；不同 provider 的 `max_tokens` 语义不完全一致 | 以各 adapter 文档为准；关键参数在评测中锁定 | 永久边界（provider 差异） |
| 事件持久化是有界异步队列 | run 结束后立即 `inspect` 可能暂缺尾部事件（秒级最终一致）；队列满（4096）丢弃新事件；基座被强杀最多丢失队列尾部——回放/归因尽力而为 | 队列满/写线程退出有一次告警；run_index 由检查点同步维护，不受影响 | 设计取舍：发布线程零磁盘 IO（同步 fsync 曾拖慢运行延迟） |
| 审计日志同步写 | 开启 `AGENT_KIT_AUDIT_LOG` 后，事件发布线程在热路径执行文件追加（无 fsync）；高频工具事件会放大写延迟 | 审计按大小滚动；生产高吞吐建议外置采集/异步 | 需求触发：审计写异步化 |
| 远端 tracer 异步队列 | `span` 入队非阻塞；队列满（缺省 1024）丢最新，后台调用失败静默（fail-open） | 增大 `AGENT_KIT_TRACER_QUEUE`；高可靠观测走 OTLP/collector | 设计取舍：观测不阻塞主链路（计数 `agent_kit_tracer_dropped_total`） |
| OTLP 导出仅 HTTP/JSON | 内建 `otlp` 不直接支持 HTTPS/gRPC；队列满或 collector 不可用时 span 丢弃（只告警一次） | 本地/同 Pod OTel Collector 接收后走 TLS/gRPC 到后端（sidecar 模式）；高可靠链路由 collector 负责重试 | 永久边界：引擎不做网络重试队列 |

## 存储

| blob 目录可指向 tmpfs | `AGENT_KIT_BLOB_DIR=/dev/shm/...` 时大结果在内存盘，重启后文件丢失；检查点里的旧引用会读取失败 | 只把可重取的大工具结果放 tmpfs；关键结果留在 `AGENT_KIT_STATE_DIR/blobs` | 运维选择（用速度换持久性） |
| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| 远端 blob GC 依赖本地 journal | 基座从未保存过的溢盘引用（外部直写插件）不被 GC 识别 | 溢盘只经引擎写入，外部写入不在威胁模型内 | 永久边界 |
| file 工具路径校验与写入非原子（TOCTOU） | 检查通过后、写入前目标被并发替换成链接的场景不设防（canonicalize 已拒绝悬空链接与外指链接） | 单基座进程内无并发写同路径的常规场景 | 永久边界（彻底关闭需 O_NOFOLLOW/openat2） |
| journal 写失败锁存保守模式 | blob_touch 失败（磁盘满/权限）后 GC 停用删除并告警，**直到基座重启**——失败窗口内保存的引用没有日志行，自愈式解除会引入误删风险 | 告警日志提示检查磁盘/权限；重启后恢复回收 | 保守与误删之间选保守（存储增长有界于 TTL + 运行时长） |
| team_notes/channels 写锁是进程内的 | 多进程共享远端 state_store 时黑板与 typed channels 的 RMW 竞态 | 单基座进程部署即无此问题 | 永久边界（随跨进程 agent 再评估） |

## 评测

| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| judge 自评偏差 | 被评模型自己评自己 | 提供强模型做 judge（扩展） | 永久边界（LLM-as-judge 固有） |

## 工程

| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| `#[must_use]` 可被 `let _ =` 绕过 | 钩子注入静默失效（仅测试受影响） | 测试内绑定 + 文档 | 永久边界（Rust 语义） |
| 默认 features 下 spawn 失败用例不编译 | release 测试计数与 TODO 基线差 1 | TODO/README 注明构建条件 | 永久边界（feature 门控即目的） |
| SDK 判分是内核语义的手工移植 | 三处手工同步 | parity 测试锁定 | 永久边界（跨语言无共享实现） |
| MCP 工具名不加前缀 | 多个 MCP server 暴露同名工具、或与内置工具同名时 `ToolRegistry::register` 报错（装配失败） | 单 server 部署；部署前确保工具名唯一 | 若需求触发再加 `<server>__` 前缀选项 |
| MCP HTTP 不支持旧版独立 SSE 通道 | 2024-11-05 的 `GET /sse` + endpoint 事件流未实现；依赖 server→client 推送（sampling/elicitation/日志）的 server 不可用 | 用 Streamable HTTP（2025-03-26）server 或 stdio；工具调用本身不依赖该通道 | 需求触发：GET 事件流 + 服务端请求回传 |
| MCP HTTP 每请求一条连接 | 无连接池，TLS 握手/建连开销叠加在每次工具调用上 | 本地 sidecar 或低 QPS；工具调用超时内可接受 | 需求触发：keep-alive 连接池 |
| MCP HTTP 不主动结束会话 | 客户端不发送 `DELETE` 终止 `Mcp-Session-Id`，server 侧会话依赖自身 TTL 回收 | server 配置较短 session TTL；短期进程重启也会断开 | 需求触发：会话生命周期 API |
| 内置 RAG 是词法检索 | TF-IDF 余弦 + BM25；同义词语义召回弱 | 语义检索用 `agentkit.retrieval` 示例（Embedder + 向量索引）经 tools 槽位接入 | 需求触发：内置 embedding 接入（需定网络/维度迁移策略） |
| 内置 guardrails `rules` 只做子串/长度/工具名 | 无正则、PII 识别、模型分类能力；大小写不敏感子串可能误报 | 复杂策略用 `guardrails` 槽位扩展（三语言 SDK 已提供 SPI） | 永久边界：内核只做机制与基线策略 |
| 远程 guardrail 故障会阻断运行 | fail-closed 设计：插件超时/断路期间 input/llm_output 检查直接拒绝（tool_args/tool_result 变错误结果） | 保证 guardrail 服务高可用；或只用内置 `rules` | 安全语义取舍（不可 fail-open） |
| MCP HTTP token 只从环境变量读取 | 不支持内置 OAuth 授权码/刷新流程；token 轮换需重启基座 | 由外部 sidecar/代理刷新 token 并注入环境变量 | 需求触发：OAuth provider 集成 |
| LocalSandbox 非隔离沙箱 | `local` 只做超时/输出上限，无文件系统/网络隔离 | 文档明示仅供本机可信命令；不可信代码接沙箱扩展 | 永久边界（沙箱强度取决于扩展实现） |
| budget_grant 仅父可授、父剩余不足即失败 | 子无法向第三方借款；父剩余不足时授予失败 | 父可先评估自身剩余；失败信息可读 | 永久边界（防预算通胀的设计选择） |
| run_command 工作区仅 local 沙箱前置 cd | 远端沙箱扩展不注入 cd——命令在插件定义的目录语义下执行 | 远端插件文档需声明其工作区语义 | 由远端沙箱契约演进 |
