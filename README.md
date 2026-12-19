# agent-framework

> **微内核 + 进程外插件**的 AI Agent 基座。Rust 引擎负责机制，Java / Python / TypeScript 负责策略。

`agent-kit` 把 Agent 必须有的机制做进 Rust 内核——预算、权限、检查点、事件、取消、挂起恢复、评测门——把每个业务不同的策略留给扩展：模型、工具、上下文策略、记忆、规划器经 **12 个槽位**以进程外插件接入。能力清单（`manifest.toml` / `manifest.json`）声明装了什么、降级到什么，启动时一次性校验。

## 为什么不是另一个同进程框架

| 同进程框架的常见问题 | agent-kit 的机制 |
|---|---|
| 插件/工具崩溃拖垮框架 | 插件跑在入口进程，与 Rust 基座进程隔离；崩溃不拖垮基座，按槽位语义降级/断开 |
| 换模型/工具要改框架代码 | 12 个槽位 + manifest 声明式装配，引擎零业务逻辑 |
| Agent 跑飞、成本失控 | 整棵运行树共享预算树（步数 + 时限 + 深度） |
| 出问题无法复盘 | 每步检查点 + 15 种结构化事件 + `inspect` 回放 + `attribute` 归因 |
| 长任务中断即丢 | 挂起/恢复带 resume token；检查点可落 file/sqlite/远端后端 |
| 多语言团队各写一套 | 一份 Rust 内核，三语言 SDK 对等，协议统一 |

## 架构

```
┌──────────────────────────────────────────────────────────────┐
│ 入口 / 扩展层   Java SDK · Python SDK · TypeScript SDK        │
│                 实现 llm / tools / context / ... 槽位         │
├──────────────────────────────────────────────────────────────┤
│ 消息管线          TCP JSON 帧：多路复用 · 取消 · 流式 · 增量   │
├──────────────────────────────────────────────────────────────┤
│ Rust 引擎         运行循环 · RBAC · 预算 · 检查点 · 事件 · 评测 │
├──────────────────────────────────────────────────────────────┤
│ 契约 + 内置实例   contracts（类型来源）· defaults（测试/降级）  │
└──────────────────────────────────────────────────────────────┘
```

默认进程模型：SDK 入口进程拉起 `agent-kit serve` 子进程，经控制连接下发任务；插件经第二条连接回调入口里的扩展。入口被强杀时 stdin 关闭，基座自行退出，不留孤儿进程。纯 Rust 薄模式（`agent-kit run`）无需入口进程。

## 当前能力（摘要）

- **12 槽位全接通**：`llm` / `tools` / `context` / `memory` / `planner` / `permission` / `hooks` / `guardrails` / `tracer` / `evals` / `state_store` / `sandbox`，支持 `replace` / `add` / `intercept` 三种扩展语义。
- **多 Agent 原语**：同步/异步 `delegate`、预算授予/回收、团队黑板 + 私有收件箱、typed channels、运行注册表、handle 级取消。
- **工具与执行**：文件三件套、git 三件套 + `code_search`（`AGENT_KIT_CODING=on`）、RAG 检索、记忆、Skills、MCP stdio / Streamable HTTP。
- **治理与可观测**：RBAC、guardrails、审计日志、整棵运行树共享的步数/时限/token/成本预算、Prometheus `/metrics`、`/healthz`、OTLP/HTTP 导出、事件回放与归因。
- **评测三层一语义**：运行门（`profile.eval`）、`agent-kit eval` CLI、三语言 SDK `evaluate()`；支持 `judge:` LLM-as-judge。
- **三语言适配器**：OpenAI 兼容适配器三语言都有；Python 另有 Anthropic / Gemini 原生适配器（工具调用 + 流式）。示例与 demo 默认用确定性模型，真实模型经适配器或自写 `llm` 插件接入。
- **模型面**：`profile.model_params` 采样参数、`profile.output_schema` 结构化输出（引擎校验 + 一次纠正）、`usage` 明细（prompt/completion/cached）与 `finish_reason`、多模态内容块（图片/文档）、推理块（thinking + signature）、工具调用流式分片；三语言 SDK 协议对等。

## 快速开始

```bash
# 1. 构建基座
cd agent-kit/core
cargo build --release

# 2. 纯内置跑一条任务（不需要任何 SDK）
./target/release/agent-kit run "hello" --manifest ../manifest.minimal.json

# 3. 校验清单
./target/release/agent-kit validate --manifest ../manifest.toml
```

SDK 入口示例与完整接入步骤见 [快速开始](agent-kit/docs/getting-started/quickstart.md) 与 [接入文档](agent-kit/docs/getting-started/integration.md)。

一次真实业务场景（IT 运维工单：RAG + 只读工具 + 危险命令审批）在 [`ops-agent-py`](ops-agent-py/README.md)；Java / TypeScript 版本分别在 [`ops-agent-demo`](ops-agent-demo/README.md) 与 [`ops-agent-ts`](ops-agent-ts/README.md)。

## 测试与基准

```bash
# Rust：364 个测试声明 / 358 实跑（6 个 bench ignored），双 feature 门禁
(cd agent-kit/core && cargo test --all-features)

# 三语言 SDK
(cd agent-kit/sdk-python && python3 -m unittest discover -s tests)   # 46（1 个可选 PG 跳过）
(cd agent-kit/sdk-typescript && npm test)                            # 30
(cd agent-kit/sdk-java && mvn test)                                  # 42

# 端到端：13 个场景（Java/Python/TS 各自作为入口 + 审批 + 四范式流水线 + 无孤儿）
./agent-kit/scripts/e2e.sh

# 回归基准（管线往返、增量历史、溢盘、事件总线……）
(cd agent-kit/core && cargo test --release --test bench -- --ignored --nocapture)
```

当前性能口径与实测数字见 [基准参考](agent-kit/docs/reference/benchmarks.md)。

## 已知限制（诚实清单）

完整清单见 [known-limitations](agent-kit/docs/process/known-limitations.md)，最影响部署的是：

- **TLS 插件多路复用仅 Unix**：Unix 上由 split I/O driver 支撑 `max_in_flight > 1`；非 Unix（Windows）TLS 插件连接退回串行。插件连接有心跳（ping/pong）与 SDK 指数退避自动重连（内核原地 rebind 稳定句柄）。
- **控制连接重连需客户端主动重放，且无控制面心跳**：带 `session_id` 的可恢复会话断开后进入宽限期（默认 30s），SDK 重连并用原 `request_id` 重放 `run`/`resume` 或 `agent.attach` 补发事件取回结果（结果缓存上限 256 条）；无 `session_id` 的旧客户端断开仍立即退出。空闲半开检测依赖 TCP/客户端调用，跨机部署仍需外部保活。
- **控制面并发在无法拆分的流上仍为串行**：普通 TCP 与 Unix TLS 控制连接支持并发 `agent.run`/`agent.resume` 与 `agent.cancel`；Boxed/非 Unix TLS 读端不可拆分，仍为串行。
- **本地沙箱非隔离**：`sandbox.builtin = "local"` 只做超时/输出上限，不可信代码请接隔离沙箱扩展。
- **多租户数据隔离不在内核**：TLS + 多令牌提供传输与认证防护；租户隔离与水平扩展是路线图项，不是现状。
- **分发**：Python wheel 可内嵌基座；Maven/npm 包尚未发布；`release.yml` 已具备多平台二进制 + SBOM + cosign 签名，但尚未打 tag 实际发布。

## 目录

```
agent-framework/
├── agent-kit/
│   ├── core/             # Rust 基座（contracts / engine / defaults）
│   ├── sdk-java/         # Java 入口 + 插件 SDK
│   ├── sdk-python/       # Python 入口 + 插件 SDK
│   ├── sdk-typescript/   # TypeScript 入口 + 插件 SDK
│   ├── docs/             # 产品 / 架构 / 工程 / 运维 / 参考文档
│   └── scripts/          # e2e、真实场景、基准辅助
├── ops-agent-demo/       # 运维 Agent（Java 版示例）
├── ops-agent-py/         # 运维 Agent（Python 版示例）
└── ops-agent-ts/         # 运维 Agent（TypeScript 版示例）
```

## 文档

- [文档索引](agent-kit/docs/INDEX.md)
- [产品概览](agent-kit/docs/product/product-overview.md) · [功能清单](agent-kit/docs/product/feature-matrix.md)
- [系统架构](agent-kit/docs/architecture/architecture.md) · [引擎内部机制](agent-kit/docs/architecture/engine-internals.md)
- [安全与 RBAC](agent-kit/docs/guides/security-rbac.md) · [部署与排障](agent-kit/docs/operations/runbook.md)
- [协议参考](agent-kit/docs/reference/protocol.md) · [配置参考](agent-kit/docs/reference/configuration.md)

## 许可

Apache-2.0，见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。安全披露与部署基线见 [SECURITY.md](SECURITY.md)。
