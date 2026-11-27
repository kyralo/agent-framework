# 已知限制与未决项

> 诚实清单。每条标注：影响、缓解、去向（修复路线或永久边界）。
> 与 [roadmap](../planning/roadmap.md) 的区别：roadmap 是"要做"，本文是"现状如此，用前须知"。

## 运行时

| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| 取消是协作式 | 已开始的工具调用不中断 | 本地工具有硬超时；远端有 deadline | 永久边界（文档语义） |
| 单基座进程 | 无多机编排/水平扩展 | — | roadmap P3：跨进程 agent |
| 不提供进程内 FFI 嵌入 | 不能把 Rust 引擎作为库链进 Python/Java/TS 进程 | Rust 薄模式（`agent-kit run`）覆盖无需扩展的场景；需要扩展时走本机回环 | 永久边界（崩溃隔离/语言中立/ABI 稳定） |
| TLS 下插件连接为串行 | TLS 插件连接无法克隆专用读线程——同一连接同时一个在途请求，multiplex 能力自动降级为 1；**调用超时会关闭连接，且 SDK 当前不自动重连**：超时后该插件在基座 registry 中保持死连接，后续调用全部失败，直到重启基座/插件。这是可用性缺陷，不只是吞吐降级 | 多路复用场景让插件走明文连接，或接受串行吞吐；生产部署需外部守护进程/重启策略 | 需求触发：TLS 下读端共享化 + 插件心跳/重连（见 TODO_PLAN） |
| 控制面无单运行取消 | `agent.run` 串行占用控制连接，无法中途停止单个运行 | 预算/步数上限兜底；SIGTERM draining 整体停止 | 需求触发：控制连接并发/取消协议（先设计 spike） |
| 无心跳与断线重连 | 控制连接断开（含空闲异常）基座即退出；SDK 不自动重连 | 入口进程与基座同生命周期（本机部署语义） | 跨机部署需求触发 |
| 委派恢复/收件箱跨重启依赖持久化 state_store | `in_memory` 后端重启即失（委派条目、草稿区、run_index） | 清单选 file/sqlite/远端后端 | 随跨进程 agent 再评估 |
| 事件持久化是有界异步队列 | run 结束后立即 `inspect` 可能暂缺尾部事件（秒级最终一致）；队列满（4096）丢弃新事件；基座被强杀最多丢失队列尾部——回放/归因尽力而为 | 队列满/写线程退出有一次告警；run_index 由检查点同步维护，不受影响 | 设计取舍：发布线程零磁盘 IO（同步 fsync 曾拖慢运行延迟） |
| 审计日志同步写 | 开启 `AGENT_KIT_AUDIT_LOG` 后，事件发布线程在热路径执行文件追加（无 fsync）；高频工具事件会放大写延迟 | 审计按大小滚动；生产高吞吐建议外置采集/异步 | 需求触发：审计写异步化 |
| OTLP 导出仅 HTTP/JSON | 内建 `otlp` 不直接支持 HTTPS/gRPC；队列满或 collector 不可用时 span 丢弃（只告警一次） | 本地/同 Pod OTel Collector 接收后走 TLS/gRPC 到后端（sidecar 模式）；高可靠链路由 collector 负责重试 | 永久边界：引擎不做网络重试队列 |

## 存储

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
