# agent-kit

Agent 骨架：**Rust 基座（各层 trait + 单个简单实例）** + **消息管线（私有协议）** + **Java 对外扩展层（SDK，同时是启动入口）**，由 `manifest.toml` 能力清单把它们串起来。

## 进程模型：Java 是入口，Rust 是基座

```
 Java 进程（应用入口）                          Rust 基座（子进程）
 ┌──────────────────────────┐                  ┌──────────────────────────┐
 │ AgentKit.start()         │── 拉起 serve ───▶│ agent-kit serve          │
 │   读 AGENT_KIT_READY 端口 │◀─ stdout 一行 ───│   监听 127.0.0.1:随机端口 │
 │ PluginRuntime  (连接 1)  │◀═ 扩展调用 ═════▶│ llm / tools 槽位的代理    │
 │ ControlClient  (连接 2)  │── run / shutdown▶│ Agent Loop               │
 └──────────────────────────┘                  └──────────────────────────┘
        启动口令：随机，经环境变量交给基座，所有连接的 hello 必须携带
        生命周期：控制连接断开 / stdin 关闭（Java 被强杀）→ 基座自行退出
```

- **连接 1（plugin）**：基座把模型层、工具等槽位的调用转发给 Java 的实现。
- **连接 2（control）**：Java 入口下发任务（`agent.run`）、请求退出（`agent.shutdown`）。
- 基座不再主动等插件；它由入口拉起，生命周期跟随入口。纯 Rust 的 `run` 命令仍保留，用于不带 Java 的开发与测试。

当前阶段只做"接口 + 一个最简实例"，不含复杂流程：没有真实模型、没有上下文压缩、没有真实沙箱。

```
agent-kit/
├── manifest.toml            # 能力清单（示例：Java 替换 llm、新增 tools）
├── manifest.minimal.json    # 纯内置，无插件
├── manifest.py.json / manifest.ts.json   # Python / TypeScript 演示的清单
├── core/                    # Rust 基座
│   ├── src/contracts/       # 契约      各槽位 trait + 线上数据模型（协议的类型来源）
│   ├── src/engine/          # 引擎      transport · supervisor · registry · guard · run_loop · state
│   ├── src/defaults/        # 内置实例  最简实现，仅用于测试与降级
│   └── tests/               # 纯 Rust 假插件 + 假入口的集成测试
├── sdk-java/                # 对外扩展层（Java，Maven 构建，JUnit 测试）
│   ├── .../spi/             # 每个功能模块的抽象接口（@Slot 标注槽位与模式）
│   ├── .../protocol/        # Envelope、帧编解码
│   ├── .../runtime/         # AgentKit（启动入口）、PluginRuntime（扩展连接）、ControlClient（控制连接）
│   └── .../demo/            # DemoApp：Java 入口，替换模型层 + 新增 greet 工具
├── sdk-python/              # 对外扩展层（Python 3.8+，仅标准库，unittest）
│   ├── agentkit/            # protocol / models / spi / runtime / entry（与 Java 侧一一对应）
│   ├── demo/                # demo_app.py：Python 入口（流式模型层 + greet/save 工具）
│   └── tests/               # 16 个单元测试
├── sdk-typescript/          # 对外扩展层（TypeScript，零运行时依赖，tsc + node:test）
│   ├── src/                 # protocol / model / spi / runtime / entry
│   ├── demo/                # demo-app.ts：Node 入口（流式模型层 + greet/save 工具）
│   └── test/                # 14 个单元测试
├── docs/                     # 系统化文档（正本）
│   ├── INDEX.md                # 文档索引（按读者意图导航）
│   ├── getting-started/        # quickstart + integration
│   ├── architecture/           # 分层架构 + 引擎内部机制 + 图
│   ├── guides/                 # 上下文/安全/工具/记忆/SDK 五大主题
│   ├── reference/              # protocol + interfaces + configuration + benchmarks
│   └── operations/             # runbook（部署/监控/排障）
└── scripts/e2e.sh           # Rust + Java 端到端联调
```

## 运行

```bash
# 基座的单元与集成测试（含纯 Rust 假入口 + 假插件走完整管线与控制连接）
# --all-features 开启 test-hooks 测试钩子（spawn 失败注入用例；CI 同款命令）
cd core && cargo test --all-features

# 纯内置，不需要 Java
cargo run -- run "what time is it" --manifest ../manifest.minimal.json

# 校验清单
cargo run -- validate --manifest ../manifest.toml

# Java SDK 的单元与集成测试（JUnit 5，覆盖协议编解码、多路复用、取消、流式、控制连接）
cd sdk-java && mvn test

# Python SDK 测试（仅标准库）
(cd sdk-python && python3 -m unittest discover -s tests)

# TypeScript SDK 测试（npm 安装依赖后）
(cd sdk-typescript && npm install && npm run build && node --test dist/test/*.test.js)

# 回归基准（增量历史线上字节、溢盘收益、压缩触发、事件丢弃、管线往返）
(cd core && cargo test --release --test bench -- --ignored --nocapture)

# Java 入口 + Rust 基座端到端（需要 JDK 17+；有 Maven 用 Maven，否则读 JACKSON_DIR）
./scripts/e2e.sh
```

`e2e.sh` 覆盖 12 个场景（含四范式流水线：Planning → Tool Use → Multi-agent → Reflection 一条编排链，不是四个并列 demo）：Java/Python/TypeScript 各自作为入口拉起基座并完成任务（含挂起批准与流式增量）；正常退出后子进程被回收；delegate 子运行；批准与拒绝两条路径；同会话共享草稿区；Java 被 `kill -9` 后基座自行退出；没有入口时纯 Rust 仍可运行。

## 用 Java 扩展：三步



1. **实现抽象接口**（`com.agentkit.sdk.spi`）

   ```java
   public final class MyLlm implements LlmProvider {
       public String name() { return "my-llm"; }
       public LlmResponse complete(CallContext ctx, LlmRequest req) { /* 调你自己的模型 */ }
   }
   ```

2. **在 manifest.toml 注册**

   ```toml
[layers.capability.llm.extensions]
plugin = "my-plugin"
mode = "replace"
required = true
fallback = "builtin"
```

3. **从 Java 入口启动**：`AgentKit` 拉起基座、接入扩展、下发任务

   ```java
   PluginRuntime plugin = PluginRuntime.builder("my-plugin").llm(new MyLlm()).tool(new MyTool()).build();
   try (AgentKit kit = AgentKit.builder().manifest(Path.of("manifest.toml")).plugin(plugin).start()) {
       RunResult r = kit.run("hello");
       System.out.println(r.answer());
   }
   ```

   基座可执行文件用 `.base(path)`、`-Dagentkit.base=...` 或环境变量 `AGENT_KIT_BASE` 指定。

## 清单规则（`manifest.toml`）

| 规则 | 说明 |
| --- | --- |
| 分层与模块 | `layers.<layer>.<module>`，层名与模块名见 `core/src/slots.rs` |
| 启用 | `enabled` 默认 `true`；只有可选模块（memory、planner、sandbox、tracer、hooks、guardrails、evals）可关闭 |
| 内置实例 | `builtin` 选内置实现（如 context 的 `simple`/`budget`、state_store 的 `in_memory`/`file`、sandbox 的 `deny`/`local`），缺省取槽位表第一个；全部接口与内置实现见 [docs/reference/interfaces.md](docs/reference/interfaces.md) |
| 扩展模式 | `replace`（单实现槽位）、`add`（多实现槽位，如 tools）、`intercept`（hooks） |
| 冲突 | 单实现槽位注册多个扩展 → 启动校验报错；多实现槽位工具重名 → 装配报错 |
| 降级 | `fallback: builtin`（默认）或 `fail`；`required: true` 表示插件必须在入口接入时已连上，否则控制连接握手失败 |
| 内容策略（guardrails） | `guardrails` 槽位 fail-closed、多实现并行：input / llm_output / tool_args / tool_result；内置 `rules` 支持拒绝子串、工具名与长度上限，复杂策略用扩展 |
| 角色（RBAC） | 顶层 `roles` 声明角色表（allow/ask/deny，条目为工具名、副作用等级或 `*`）；`profiles.*.roles` 指派，`run` 请求 `roles` 声明主体角色；`policy.permission` 选内置 `rbac` 启用；被拒工具对模型隐藏 |
| 未接通的槽位 | 注册扩展会被校验拒绝，而不是静默忽略 |

## 内置实例（降级策略）

每个功能模块都有可实际使用的 Rust 内置实现，扩展不可用时按清单降级到它们：

- `context: budget` 带字符预算的两级压缩（截断旧工具结果 → 滚动窗口）；`state_store: file` 检查点落盘、基座重启可恢复；`sandbox: local` 本机执行能力（超时与输出上限，非隔离，默认仍是 `deny`；命令执行经 `Sandbox::exec`，覆盖面见"已知限制"）；评测支持 `exact:`/`starts:`/`ends:` 规则前缀；记忆有遗忘上限；CLI 审批在终端问 y/n（`PromptFrontend`）。
- 可调环境变量：`AGENT_KIT_CONTEXT_BUDGET`（默认 24000 字符）、`AGENT_KIT_STATE_DIR`（默认 `./.agent-kit-state`）、`AGENT_KIT_SANDBOX_TIMEOUT_MS`（默认 10000）。

## 当前接通范围与已知限制

- **管线已接通**：全部 12 个槽位——`llm`（replace）、`tools`（add）、`permission`（replace，fail-closed）、`hooks`（intercept，fail-open）、`guardrails`（add，fail-closed，四阶段并行）、`context`（replace，fail-open 回退内置组装器）、`memory` / `planner` / `state_store`（replace，错误透传——检查点保存失败使该 run Failed）、`tracer`（replace，fail-open；内置 `stderr` / `otlp`）、`evals`（replace，fail-closed）、`sandbox`（replace，`local`/扩展注册 `run_command`）。三语言 SDK 已支持全部槽位的实现注册（state_store 以不透明 JSON 透传）。
- **多路复用与增量历史**：插件在握手时声明 `capabilities.multiplex` 与 `max_in_flight` 即可同连接并发处理多个请求；声明 `capabilities.incremental_history` 后 llm 请求按"基准 id + 后缀"发送（每步线上字节 O(新增) 而非 O(全部历史)，SDK 缓存透明重建，miss 自动全量重发）；未声明的旧插件自动退回旧语义。内核超时后向声明了 `capabilities.cancel` 的插件发 `cancel` 帧，插件侧 `CallContext.cancelled()` 可提前退出。
- **流式 + 实时推送**：模型层声明 `streaming()` 后可经 `DeltaEmitter` 发 `llm.delta` 增量事件；未声明的实现自动退化为"一次完整增量"。控制连接把每个事件作为 `event` 帧实时推给入口（等待 run 期间即可看到增量），响应里仍带完整集合。
- **并行执行**：同一步内的只读工具与 `delegate` 子运行按 `limits.parallel_tools` 并行（权限与 hooks 前置检查保持顺序），写类工具串行作批次边界，结果按调用顺序写回。
- **MCP 工具生态**：`tools.builtin = "mcp"` 支持 stdio（`config.command/args/env`）与 Streamable HTTP（`config.url`，JSON/SSE 响应、`Mcp-Session-Id`、HTTPS + `bearer_token_env`），自动发现并注册工具；工具副作用默认 `write`，可用 `config.side_effects` 按名覆盖；`config.timeout_ms` 控制工具调用超时；stdio 连接多路复用（读线程按 JSON-RPC id 分发），HTTP 每请求一条连接、天然并发；server 的 stderr 经内核日志转发（JSON 模式下不污染日志流）。
- **自动评测门**：profile 配 `eval.expect` 后每次运行结束自动判分并发布 `eval_completed`；`eval.require_pass = true` 时未通过使 run 失败（流水线回归门）。
- **反思（Reflection）**：profile 声明 `review` 即启用评审门——答案先经 critic profile 的子运行审查（PASS / 反馈修订循环），修订次数硬顶、消耗共享步数预算，每轮发 `review_looped` 事件。
- **自动评测门**：profile 配 `eval.expect` 后每次运行结束自动判分并发布 `eval_completed`（带 answer_preview）；`eval.require_pass = true` 时未通过使 run 失败（流水线回归门）。`judge:<标准>` 前缀走 LLM-as-judge（与 eval CLI 同语义）。
- **每 profile 模型路由**：llm 槽位扩展可带 `model` 标签声明命名模型（不占单实现基数）；profile 配 `llm = "<模型名>"` 后该 profile 的全部运行路由到对应插件——评审者用便宜模型、执行者用强模型的分层配置落地。
- **typed channels**：`channel_write/read`——会话级结构化协作状态（JSON schema 校验 + replace/append/merge 合并语义），与黑板（便签）互补。
- **预算再协商**：异步子运行持独立预算（授予额 = min(父剩余, profile.max_steps)），`budget_grant` 由父从自己剩余中转入——总上限不被突破。
- **异步委派重启恢复**：委派条目持久化，基座重启后中断子运行自动转挂起（合成 resume token），标准 `agent.resume` 续跑。
- **TLS 与多令牌认证**：`AGENT_KIT_TLS_CERT/KEY` 使基座监听升级为 rustls TLS——控制与插件连接共用同一监听（插件连接为串行，multiplex 自动降级为 1）；SDK 三语言 tls/tlsInsecure 选项覆盖控制与插件双端；`AGENT_KIT_TOKENS` 多令牌集合认证。
- **异步 delegate**：`delegate` 增加可选 `async = true`——子运行在独立线程驱动（同一棵预算树、同一会话、角色/深度与同步同语义），立即返回 handle；内置 `delegate_result` 按 handle 轮询结果（含 child_run_id）或 `cancel=true` 在子树步骤边界取消（取消标记组合式沿预算树传播，嵌套异步子委派一并停止）；事件 `delegate_started` 通知父运行。进程退出时未完成的子运行被放弃（尽力而为语义），draining 会等待后台子运行排空。
- **多智能体（共享黑板 + 定向消息）**：内置 `team_note_write`/`team_note_read` 会话级团队笔记，同会话所有运行（含子运行）可见，存储复用草稿区受 64 KiB 上限约束；`team_note_write` 支持 `to` 定向收件人（run_id/profile 名），`team_note_read` 用 `for` 只看广播与发给自己的条目。
- **规划（Planning）**：引擎内置待办板机制——`todo_write` 工具供模型自我规划/重规划（当前计划每步注入 system 提示）；Planner 槽位的分解结果自动种子化为初始待办（plan-then-execute）；待办随检查点保存，挂起/恢复不丢计划，变更发 `todo_updated` 事件。分解与重规划的策略归模型/扩展。
- **token 成本**：工具结果超过 `limits.result_ref_bytes`（缺省 64 KiB）即溢盘为引用，历史留摘要、模型经内置 `read_reference` 按需读取；上下文组装按 `limits.context_budget`（缺省 24000 字符）两级压缩并发布 `context_compressed` 事件。检查点的 file 后端按消息级增量追加（每步 O(新增) 而非 O(全部历史)）。
- 没有心跳与断线重连；控制面无单运行取消（预算/关停兜底）；管线增量历史传输与大负载二进制编码未做。
- 入口的任务串行：控制连接上同一时刻只有一个在途任务（事件本身已实时推送）。
- **沙箱覆盖命令执行**：`sandbox.builtin = "local"` 显式配置后，`run_command` 与 coding 工具（git 三件套）的命令执行都经 `Sandbox::exec`（工作区 cd + 超时强杀 + 输出上限，非隔离；git 参数经 shell 引用转义防注入；工作区根 = manifest `[sandbox.config] workdir` > `AGENT_KIT_WORKDIR` > cwd，远端沙箱的目录语义由插件定义）；`deny`（默认）不注册 `run_command`、coding 工具直接执行（受 RBAC/审批管控）。文件三件套是 fs 操作而非命令执行——`AGENT_KIT_WORKDIR` 路径约束即其边界，不经沙箱；code_search 只读文件内容，同样不经沙箱。本地与 MCP 工具受各自 `ToolSpec.timeout_ms` 硬超时约束：超时返回错误结果、运行继续（同步 trait 无抢占式取消，卡死的调用线程被放弃）。
- 基座与入口默认本机回环明文 TCP + 随机口令；跨机部署启用 TLS（`AGENT_KIT_TLS_CERT/KEY`，配置无效时 fail-closed）与多令牌（`AGENT_KIT_TOKENS`）——TLS 覆盖控制与插件连接（插件连接为串行，multiplex 降级为 1）。
- 基座二进制的分发（按平台打进 jar、版本校验）尚未做，目前由使用者指定路径。
- 会话状态在内核；检查点默认在内存，清单选 `state_store: file` 后跨重启持久化（file 后端按消息级增量追加，每步写入 O(新增消息)）。检查点带 `state_version`——高于引擎版本的检查点明确拒绝加载。
- **真实模型接入**：Rust 基座只内置确定性 `echo`（测试/降级）；真实模型经 SDK 的 OpenAI 兼容适配器或自写 llm 插件接入（三语言 SDK 均内置适配器），不在基座内捆绑 HTTP 客户端。
- **事件回放与 blob GC（全后端）**：本地 sqlite 日志库（`AGENT_KIT_STATE_DIR/agent-kit.db`）承载事件流 + run_index + blob 引用日志，任何检查点后端下 `inspect`/`attribute` 都可用；blob GC 周期执行（journal + TTL，缺省 7 天 / 1h；空日志保护——日志缺失时绝不误删溢盘文件）；审计日志 `AGENT_KIT_AUDIT_LOG`（治理事件 JSONL 落盘 + 滚动）；事件保留期 `AGENT_KIT_EVENT_RETENTION_DAYS`（缺省 30 天）。
- **沙箱覆盖面**：命令执行（`run_command` 与 git 三件套）经沙箱路由（`deny`/未配置时 git 直接执行，受 RBAC/审批管控）；文件三件套有工作区路径约束、code_search 只读——均不经沙箱。`local` 沙箱本身非隔离。
- 同步 trait + 标准库线程，未引入异步运行时；并发会话数吃紧时再依据基准决定。
- **安全与运维**：漏洞披露与部署基线见 [SECURITY.md](../SECURITY.md)；状态目录备份/恢复用 `agent-kit backup` / `agent-kit restore`（`VACUUM INTO` 快照 + SHA-256 清单 + `integrity_check`，见 [runbook](docs/operations/runbook.md)）。
