# agent-kit

> 微内核 + 进程外插件的 AI Agent 基座：Rust 管机制，Java / Python / TypeScript 管策略。

Agent 必须有的机制（预算、权限、检查点、事件、取消、挂起恢复、评测门）在 Rust 内核；每个业务不同的策略（模型、工具、上下文、记忆、规划器……）经 **12 个槽位**以进程外插件接入。`manifest.toml` / `manifest.json` 声明装了什么、降级到什么，启动时一次性校验。

## 进程模型

```
 Java / Python / TS 入口进程                    Rust 基座（子进程）
 ┌──────────────────────────┐                  ┌──────────────────────────┐
 │ AgentKit.start()         │── 拉起 serve ───▶│ agent-kit serve          │
 │   读 AGENT_KIT_READY 端口 │◀─ stdout 一行 ───│   监听 127.0.0.1:随机端口 │
 │ PluginRuntime  (连接 1)  │◀═ 扩展调用 ═════▶│ llm / tools / ... 槽位代理│
 │ ControlClient  (连接 2)  │── run / shutdown▶│ Agent Loop               │
 └──────────────────────────┘                  └──────────────────────────┘
        启动口令：随机，经环境变量交给基座，所有连接的 hello 必须携带
        生命周期：控制连接断开 / stdin 关闭（入口被强杀）→ 基座自行退出
```

- **插件连接**：基座把槽位调用转发给入口里的扩展实现，支持多路复用、取消、流式与增量历史。
- **控制连接**：入口下发 `agent.run` / `agent.resume` / `agent.status` / `agent.list_runs`，事件实时回推。
- **Rust 薄模式**：`agent-kit run` 不拉入口进程，直接用内置实现跑任务（CI / 批量 / 降级）。

## 分层

```
contracts ← engine ← defaults
              ↑
      三语言 SDK（进程外）
```

- `core/src/contracts/`：各槽位 trait + 线上数据模型（协议类型来源）
- `core/src/engine/`：transport · supervisor · registry · guard · run_loop · state（纯机制）
- `core/src/defaults/`：内置实例（测试与降级用，不承载业务策略）
- `sdk-java/` · `sdk-python/` · `sdk-typescript/`：入口 + 插件双端 SDK，SPI 对等

## 快速开始

```bash
# 基座测试（--all-features 开启 test-hooks 注入用例；CI 同款）
cd core && cargo test --all-features

# 纯内置，不需要 SDK
cargo run -- run "what time is it" --manifest ../manifest.minimal.json

# 校验清单
cargo run -- validate --manifest ../manifest.toml

# Java SDK（JUnit 5）
cd sdk-java && mvn test

# Python SDK（仅标准库）
(cd sdk-python && python3 -m unittest discover -s tests)

# TypeScript SDK（Node 18+）
(cd sdk-typescript && npm install && npm test)

# 回归基准
(cd core && cargo test --release --test bench -- --ignored --nocapture)

# 端到端：13 个场景（三语言入口 + 审批 + 四范式流水线 + 无孤儿）
./scripts/e2e.sh
```

5 分钟完整接入见 [quickstart](docs/getting-started/quickstart.md)，真实模型与工具接入见 [integration](docs/getting-started/integration.md)。

## 用 Java 扩展：三步

1. **实现抽象接口**（`com.agentkit.sdk.spi`）

   ```java
   public final class MyLlm implements LlmProvider {
       public String name() { return "my-llm"; }
       public LlmResponse complete(CallContext ctx, LlmRequest req) { /* 调你的模型 */ }
   }
   ```

2. **在 manifest 注册**

   ```toml
   [layers.capability.llm.extensions]
   plugin = "my-plugin"
   mode = "replace"
   required = true
   fallback = "builtin"
   ```

3. **从入口启动**：`AgentKit` 拉起基座、接入扩展、下发任务

   ```java
   PluginRuntime plugin = PluginRuntime.builder("my-plugin").llm(new MyLlm()).tool(new MyTool()).build();
   try (AgentKit kit = AgentKit.builder().manifest(Path.of("manifest.toml")).plugin(plugin).start()) {
       RunResult r = kit.run("hello");
       System.out.println(r.answer());
   }
   ```

   基座可执行文件用 `.base(path)`、`-Dagentkit.base=...` 或环境变量 `AGENT_KIT_BASE` 指定。
   Python / TypeScript 的三步同构，见 [SDK 开发指南](docs/guides/sdk-development.md)。

## 清单规则

| 规则 | 说明 |
|---|---|
| 分层与模块 | `layers.<layer>.<module>`，层名与模块名见 [interfaces](docs/reference/interfaces.md) |
| 启用 | `enabled` 默认 `true`；可选槽位（memory、planner、sandbox、tracer、hooks、guardrails、evals）可关闭 |
| 内置实例 | `builtin` 选内置实现（如 context 的 `simple`/`budget`/`layered`、state_store 的 `in_memory`/`file`/`sqlite`、sandbox 的 `deny`/`local`） |
| 扩展模式 | `replace`（单实现槽位）、`add`（多实现槽位，如 tools）、`intercept`（hooks） |
| 冲突 | 单实现槽位注册多个扩展 → 启动校验报错；多实现槽位工具重名 → 装配报错 |
| 降级 | `fallback: builtin`（默认）或 `fail`；`required: true` 表示插件必须在入口接入时已连上 |
| RBAC | 顶层 `roles` 声明 allow/ask/deny（工具名、副作用等级或 `*`）；`profiles.*.roles` 指派 |
| 内容策略 | `guardrails` fail-closed、多实现并行：input / llm_output / tool_args / tool_result |
| 模型路由 | llm 扩展可带 `model` 标签；`profile.llm = "<模型名>"` 按 profile 路由 |

## 当前接通范围

- **12 槽位全部接通**：`llm`（replace）、`tools`（add）、`context`（replace）、`memory`（replace）、`planner`（replace）、`permission`（replace，fail-closed）、`hooks`（intercept，fail-open）、`guardrails`（add，fail-closed）、`tracer`（replace，fail-open）、`evals`（replace，fail-closed）、`state_store`（replace）、`sandbox`（replace）。三语言 SDK 都能注册实现（state_store 以不透明 JSON 透传）。
- **管线能力**：插件握手声明 `capabilities.multiplex` / `max_in_flight` / `cancel` / `streaming` / `incremental_history`；未声明的旧插件自动退回旧语义。
- **多 Agent**：同步/异步 `delegate`、预算 `budget_grant` / `budget_reclaim`、团队黑板 + 私有收件箱、`channel_write/read`、运行注册表、handle 级取消、异步委派重启恢复。
- **工具与执行**：文件三件套、git 三件套 + `code_search`（`AGENT_KIT_CODING=on`）、RAG 检索、记忆、Skills、MCP stdio / Streamable HTTP。
- **上下文与成本**：大结果溢盘 + `read_reference`、预算两级压缩 + 可选 LLM 摘要器、增量历史、按 profile 模型路由、整棵运行树共享的步数/时限/token/成本预算（成本按 `profile.pricing` 计算）。
- **模型面**：`profile.model_params` 采样参数、`profile.output_schema` 结构化输出（校验 + 一次纠正轮）、`usage` 明细（prompt/completion/cached）与 `finish_reason`、多模态内容块、推理块（signature 回传）、工具调用流式分片。
- **治理**：RBAC、guardrails、审计日志、`/metrics` + `/healthz`、OTLP/HTTP、优雅关停、备份/恢复。
- **评测**：运行门、`agent-kit eval`（Pass@k / Pass^k）、三语言 SDK `evaluate()`、`judge:` LLM-as-judge。

完整状态与入口见 [功能清单](docs/product/feature-matrix.md)。

## 已知限制（摘要）

完整诚实清单见 [known-limitations](docs/process/known-limitations.md)。部署前最需要知道：

- **TLS 插件多路复用仅 Unix**：Unix 上由 split I/O driver 支撑 `max_in_flight > 1`；非 Unix TLS 退回串行。插件连接有心跳（ping/pong）与 SDK 自动重连（内核原地 rebind 稳定句柄）。
- **控制连接重连需客户端主动重放，且无控制面心跳**：带 `session_id` 的可恢复会话断开后进入宽限期（默认 30s），SDK 重连并用原 `request_id` 重放 `run`/`resume` 或 `agent.attach` 补发事件取回结果（结果缓存上限 256 条）；无 `session_id` 的旧客户端断开仍立即退出。空闲半开检测依赖 TCP/客户端调用，跨机部署仍需外部保活。
- **控制面并发在无法拆分的流上仍串行**：普通 TCP 与 Unix TLS 控制连接支持并发 `agent.run`/`agent.resume` 与 `agent.cancel`；Boxed/非 Unix TLS 退回串行。
- **本地沙箱非隔离**：`sandbox.builtin = "local"` 只做超时/输出上限；不可信代码接隔离沙箱扩展。
- **多租户隔离不在内核**：TLS + 多令牌提供传输与认证防护；租户隔离与水平扩展是路线图项。
- **分发**：Python wheel 可内嵌基座；Maven/npm 包尚未发布；`release.yml` 具备多平台二进制 + SBOM + cosign，但尚未打 tag 实际发布。
- **同步 trait + 标准库线程**：未引入异步运行时；并发会话数吃紧时依据压测决定（当前非目标）。

## 测试基线

| 层 | 数量 | 命令 |
|---|---|---|
| Rust | 364 声明 / 358 实跑（6 个 bench ignored） | `cd core && cargo test --all-features --features test-tls` |
| Python SDK | 46（1 个可选 PG 测试跳过） | `cd sdk-python && python3 -m unittest discover -s tests` |
| TypeScript SDK | 30 | `cd sdk-typescript && npm test` |
| Java SDK | 42 | `cd sdk-java && mvn test` |
| 端到端 | 13 个场景 | `./scripts/e2e.sh` |

CI：Rust 双 feature（test + clippy 各两次）+ 三语言 SDK + PostgreSQL 集成 + Docker 冒烟 + `cargo audit` / `npm audit`，见 [ci-cd](docs/engineering/ci-cd.md)。

## 目录

```
agent-kit/
├── manifest.toml              # 示例清单（Java 插件替换 llm + 新增 tools）
├── manifest.minimal.json      # 纯内置，无插件
├── manifest.py.json / .ts.json
├── core/                      # Rust 基座
│   ├── src/contracts/         # 契约
│   ├── src/engine/            # 引擎机制
│   ├── src/defaults/          # 内置实例
│   └── tests/                 # 集成测试（假插件/假入口/真实 TLS/文档契约）
├── sdk-java/                  # Java 入口 + 插件 SDK
├── sdk-python/                # Python 入口 + 插件 SDK（含 wheel 打包）
├── sdk-typescript/            # TypeScript 入口 + 插件 SDK
├── docs/                      # 产品/架构/工程/运维/参考文档
└── scripts/                   # e2e、真实场景、mock LLM
```

## 文档

- [文档索引](docs/INDEX.md)
- [产品概览](docs/product/product-overview.md) · [功能清单](docs/product/feature-matrix.md) · [路线图](docs/planning/roadmap.md)
- [系统架构](docs/architecture/architecture.md) · [引擎内部机制](docs/architecture/engine-internals.md) · [多 Agent](docs/architecture/multi-agent.md)
- [协议参考](docs/reference/protocol.md) · [接口汇总](docs/reference/interfaces.md) · [配置参考](docs/reference/configuration.md) · [基准](docs/reference/benchmarks.md)
- [安全与 RBAC](docs/guides/security-rbac.md) · [部署与排障](docs/operations/runbook.md)

## 许可

Apache-2.0，见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。安全披露见 [SECURITY.md](../SECURITY.md)。
