# 功能清单（功能文档）

> 状态口径：✅ 已落地（有测试锚定） · 🔨 部分落地 · 📋 路线图（见 [roadmap](../planning/roadmap.md)）。
> 每项功能标注入口（怎么用）与深入文档（怎么读）。

## 1. 运行与编排

| 功能 | 状态 | 入口 | 深入文档 |
|---|---|---|---|
| ReAct 运行循环（显式状态机 + 每步检查点） | ✅ | `agent-kit run "<prompt>"` | [run-loop 设计](../engineering/design/run-loop.md) |
| 多 profile（每个 agent 一套步数/工具白名单/模型） | ✅ | manifest `profiles` | [registry 设计](../engineering/design/registry-manifest.md) |
| 每 profile 模型路由（评审者便宜模型/执行者强模型） | ✅ | `profile.llm = "<命名模型>"` | [registry 设计](../engineering/design/registry-manifest.md) |
| 同步委派（父→子运行，共享预算树/会话/角色） | ✅ | 内置工具 `delegate` | [协作设计](../engineering/design/collaboration.md) |
| 异步委派（后台线程 + handle 轮询 + handle 级取消） | ✅ | `delegate {async:true}` + `delegate_result` | [协作设计](../engineering/design/collaboration.md) |
| delegate 结果验证（PASS 协议复核，失败≠结果无效） | ✅ | `delegate {verify:{profile,expect}}` | [协作设计](../engineering/design/collaboration.md) |
| 预算回收（父回收子未使用余额，与授予对称） | ✅ | 内置工具 `budget_reclaim {handle,steps}` | [协作设计](../engineering/design/collaboration.md) |
| 挂起/恢复（人工审批，resume_token） | ✅ | SDK `resume(token, approve)` / 控制协议 `agent.resume` | [run-loop 设计](../engineering/design/run-loop.md) |
| 检查点版本化（高于引擎版本的检查点明确拒绝） | ✅ | 自动（`state_version`） | [run-loop 设计](../engineering/design/run-loop.md) |
| 跨 run 会话历史（加载/写回 SessionSnapshot） | ✅ | SDK `continue_session` / 控制协议同名字段；需 state_store 支持 | [协议参考](../reference/protocol.md) |
| 控制面并发 + 单 run 取消（TCP / Unix TLS） | ✅ | 并发 `agent.run` + `agent.cancel {run_id}`；无法拆分的流仍串行 | [协议参考](../reference/protocol.md) |
| 反思评审门（critic profile 审查 + 修订循环） | ✅ | `profile.review` | [run-loop 设计](../engineering/design/run-loop.md) |
| 流式输出（llm_delta 事件，前端订阅） | ✅ | Frontend 契约 | [协议参考](../reference/protocol.md) |
| 模型采样参数（temperature/top_p/max_tokens/...） | ✅ | `profile.model_params` | [配置参考](../reference/configuration.md) |
| 结构化输出（JSON Schema + 一次纠正轮） | ✅ | `profile.output_schema` | [协议参考](../reference/protocol.md) |
| 多模态内容块（图片/文档/音频） | ✅ | `Message.parts` / `ToolResult.parts` | [协议参考](../reference/protocol.md) |
| 推理块（thinking + signature 回传） | ✅ | `ContentPart::Reasoning` | [协议参考](../reference/protocol.md) |
| 工具调用流式分片（id/name/arguments_delta） | ✅ | `llm.delta` 的 `tool_call` 字段 | [协议参考](../reference/protocol.md) |

## 2. 协作与共享状态

| 功能 | 状态 | 入口 | 深入文档 |
|---|---|---|---|
| 团队黑板（会话级广播，CAS 版本乐观锁） | ✅ | 内置工具 `team_note_write/read` | [协作设计](../engineering/design/collaboration.md) |
| 私有收件箱（`to` 定向投递，不占板上限） | ✅ | `team_note_write {to:"..."}` | [协作设计](../engineering/design/collaboration.md) |
| 收件箱自动投递（对活跃运行的消息进入其上下文，消费即清除） | ✅ | `team_note_write {to:"<run_id>"}` | [协作设计](../engineering/design/collaboration.md) |
| 运行注册表（活跃运行列举 / 按 run_id 寻址） | ✅ | SDK `listRuns()` / 控制协议 `agent.list_runs` | [协作设计](../engineering/design/collaboration.md) |
| 预算再协商（父向异步子转入步数，总上限不破） | ✅ | 内置工具 `budget_grant {handle, steps}` | [协作设计](../engineering/design/collaboration.md) |
| typed channels（schema 校验 + replace/append/merge） | ✅ | 内置工具 `channel_write/read` | [typed channels](../engineering/design/typed-channels.md) |
| 异步委派重启恢复（中断子运行转挂起可续跑） | ✅ | `agent.resume` / `delegate_result`（interrupted 视图） | [协作设计](../engineering/design/collaboration.md) |
| TLS（rustls，控制 + 插件连接；Unix 插件多路复用） | ✅ | `AGENT_KIT_TLS_CERT/KEY`；SDK `tls/tlsInsecure` 选项（控制与插件双端）；非 Unix TLS 插件退回串行 | [安全指南](../guides/security-rbac.md) |
| 插件心跳（ping/pong，半开检测） | ✅ | 握手 `capabilities.heartbeat`；`AGENT_KIT_HEARTBEAT_MS`（缺省 30s） | [协议参考](../reference/protocol.md) |
| 插件断线重连（指数退避 + 稳定句柄 rebind） | ✅ | SDK 入口自动重连；内核按插件名原地替换连接 | [协议参考](../reference/protocol.md) |
| 多令牌认证（AGENT_KIT_TOKENS 集合） | ✅ | env | [安全指南](../guides/security-rbac.md) |
| 待办板（planner 结果种子化 + 模型重规划） | ✅ | 内置工具 `todo_write` | [engine-internals](../architecture/engine-internals.md) |
| 会话草稿区（外循环编排状态，随检查点落盘） | ✅ | SDK `scratchPut/scratchGet` | [协议参考](../reference/protocol.md) |

## 3. 工具与执行

| 功能 | 状态 | 入口 | 深入文档 |
|---|---|---|---|
| 文件三件套（读/精确替换/整写，工作区约束） | ✅ | `file_read` / `file_edit` / `file_write` | [工具设计](../engineering/design/tools-and-sandbox.md) |
| git 三件套 + 代码搜索 | ✅ | `AGENT_KIT_CODING=on` | [工具设计](../engineering/design/tools-and-sandbox.md) |
| 沙箱（本地命令执行，非隔离；deny 默认） | ✅ | manifest `sandbox.builtin = "local"` | [工具设计](../engineering/design/tools-and-sandbox.md) |
| MCP 客户端：stdio（多路复用）+ Streamable HTTP（JSON/SSE、会话、HTTPS） | ✅ | tools 槽位 `builtin = "mcp"`（`command` 或 `url`） | [工具设计](../engineering/design/tools-and-sandbox.md) |
| 稠密检索扩展接口（可换 Embedder；kb_add/kb_search） | ✅（Python 参考） | `agentkit.retrieval` + tools 槽位 | [SDK 设计](../engineering/design/sdk-design.md) |
| 大结果溢盘 + 按需读取 | ✅ | 自动（`result_ref_bytes`）+ `read_reference` | [上下文指南](../guides/context-engineering.md) |
| 工具索引模式（>20 个工具自动降 token） | ✅ | 自动 | [tool_detail](../guides/tool-development.md) |
| Skills 渐进披露 | ✅ | `AGENT_KIT_SKILLS_DIR` | [工具开发指南](../guides/tool-development.md) |

## 4. 记忆与检索

| 功能 | 状态 | 入口 | 深入文档 |
|---|---|---|---|
| 用户记忆（混合存储 + 记忆工具挂钩） | ✅ | `AGENT_KIT_MEMORY=on` | [memory-and-rag](../guides/memory-and-rag.md) |
| 会话内检索知识库（中文分块；BM25 + TF-IDF RRF 混合排序） | ✅ | `AGENT_KIT_RAG=on` → `retrieval_add` / `retrieval_search` | [memory-and-rag](../guides/memory-and-rag.md) |
| 经验沉淀（非平凡成功 run 自动存 experience 标签） | ✅ | memory 槽位或 `AGENT_KIT_MEMORY=on`（否则落会话草稿区） | [memory-and-rag](../guides/memory-and-rag.md) |

## 5. 上下文工程

| 功能 | 状态 | 入口 | 深入文档 |
|---|---|---|---|
| 预算两级压缩（截断→丢弃，丢弃段附归档脉络行） | ✅ | `limits.context_budget`（layered） | [context-engineering](../guides/context-engineering.md) |
| 分层组装 + LLM 摘要器 | ✅ | `context.builtin = "layered"` + `summarizer = "llm"` | [context-engineering](../guides/context-engineering.md) |
| 增量历史（只传后缀，provider 缓存友好） | ✅ | 管线自动 | [管线设计](../engineering/design/pipeline-protocol.md) |

## 6. 安全与治理

| 功能 | 状态 | 入口 | 深入文档 |
|---|---|---|---|
| RBAC 角色 + 工具白名单 | ✅ | manifest `permission.builtin = "rbac"` | [security-rbac](../guides/security-rbac.md) |
| Hook 六类挂点（run/llm/tool/context/memory/suspend） | ✅ | hooks 槽位扩展 | [hooks-guide](../guides/hooks-guide.md) |
| 内容策略 guardrails（input/llm_output/tool_args/tool_result，fail-closed、并行） | ✅ | `guardrails` 槽位（内置 `rules` 或扩展） | [configuration](../reference/configuration.md) |
| 预算树（步数+时限+token+成本，子运行共享扣减） | ✅ | manifest `limits` + `profile.pricing` | [run-loop 设计](../engineering/design/run-loop.md) |
| handle 级取消（组合标记沿树传播，嵌套异步全停） | ✅ | `delegate_result {cancel:true}` | [协作设计](../engineering/design/collaboration.md) |
| 优雅关停（SIGTERM draining，等异步子运行） | ✅ | `agent-kit serve` | [runbook](../operations/runbook.md) |
| Prometheus 指标（/metrics，仅本机 GET） | ✅ | `AGENT_KIT_METRICS_PORT=9090 agent-kit serve ...` | [runbook](../operations/runbook.md) |
| /healthz 探活端点（metrics 端口） | ✅ | `GET http://127.0.0.1:9090/healthz` | [runbook](../operations/runbook.md) |
| 审计日志（治理事件 JSONL + 大小滚动） | ✅ | `AGENT_KIT_AUDIT_LOG=path agent-kit serve ...` | [runbook](../operations/runbook.md) |
| OpenTelemetry OTLP/HTTP 导出（后台批量、非阻塞） | ✅ | `OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 agent-kit serve ...` | [configuration](../reference/configuration.md) |

## 7. 评测与可观测

| 功能 | 状态 | 入口 | 深入文档 |
|---|---|---|---|
| 运行门（每次运行自动判分，可 fail run） | ✅ | `profile.eval.require_pass` | [评测设计](../engineering/design/eval-system.md) |
| eval CLI（Pass@k / Pass^k / 步数 / tokens） | ✅ | `agent-kit eval --task-set ...` | [评测设计](../engineering/design/eval-system.md) |
| SDK evaluate（三语言，judge 回调） | ✅ | `AgentKit.evaluate(...)` | [评测设计](../engineering/design/eval-system.md) |
| LLM-as-judge（`judge:<标准>` 前缀） | ✅ | expect 前缀 | [评测设计](../engineering/design/eval-system.md) |
| LLM usage 明细（prompt/completion/cached + finish_reason） | ✅ | `llm_usage` 事件 / `LlmResponse.usage` | [协议参考](../reference/protocol.md) |
| 会话回放 / 运行归因（事件日志全后端可用；异步落盘，运行刚结束可能秒级滞后） | ✅ | `agent-kit inspect` / `attribute` | [runbook](../operations/runbook.md) |

## 8. 扩展与集成

| 功能 | 状态 | 入口 | 深入文档 |
|---|---|---|---|
| 12 槽位全接通（进程外插件） | ✅ | manifest `extensions` | [registry 设计](../engineering/design/registry-manifest.md) |
| 三语言 SDK（入口 + 插件双端，SPI 对等） | ✅ | sdk-java / sdk-python / sdk-typescript | [SDK 设计](../engineering/design/sdk-design.md) |
| OpenAI 适配器示例 | ✅ | 各 SDK `adapters` | [SDK 设计](../engineering/design/sdk-design.md) |
| Anthropic / Gemini 原生适配器 | ✅（Python 参考） | `agentkit.adapters.AnthropicAdapter/GeminiAdapter`（零依赖；工具调用/流式） | [SDK 设计](../engineering/design/sdk-design.md) |
| 清单校验（一次性报全部问题 + 保留名/参数校验） | ✅ | `agent-kit validate --manifest ...` | [registry 设计](../engineering/design/registry-manifest.md) |
| 跨进程 agent 寻址（typed channels 已落地） | 📋 | — | [roadmap](../planning/roadmap.md) |
