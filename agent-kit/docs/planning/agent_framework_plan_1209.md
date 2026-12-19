# kyralo/agent-framework（`agent-kit`）架构评估与商业化演进计划

> 版本：2026-12-09 评审修订版（原稿同日）。
> 评审口径：以仓库当前代码、CI 与文档为准；文中 `文件:行` 均可在仓库内直接定位。
> 评审假设：单人全职开发、无外部团队与预算。若资源条件不同，排期按人力/资金线性调整；文中的工作量是量级估算，不是承诺。

---

## 0. 评审结论

**方向成立，但原稿不能直接作为执行计划。** 三类问题必须先修正：

1. **现状失真**：原稿的 8 项优化里，`[OPT-1]` 在 Unix 已生产化落地，`[OPT-2]` 的插件心跳/指数退避重连已落地，`[OPT-6]` 的 SIGTERM 优雅排水已落地；`[OPT-3]` 的前提“换行分隔 JSON 帧”与代码不符（实际是 4 字节大端长度前缀 + JSON，单帧上限 16 MiB）。此外，“contracts 为单一类型真源”“12 个槽位全部外置”也不准确：Rust 契约是参考实现，三语言 SDK 是手工移植 + parity 测试锁定；槽位可外置，内置实现仍可留在核内。
2. **技术路线有硬伤**：`[OPT-1]` 提出 `tokio::io::split`，但内核是同步 std 线程模型，引入 tokio 等于启动被项目明确列为“非目标/延期”的异步迁移；`[OPT-2]` 承诺“工具调用不重复执行”，协议层无法保证 exactly-once；`[OPT-3]` 的“共享内存引用传递”要求 Rust/Python/Java/TS 四端共享内存 ABI，工程量与收益不成比例；`[OPT-7]`/`[OPT-8]` 把多租户、强沙箱、分布式状态、Web 控制台压进各 4 周，实际是 6–12 个月团队级工程。
3. **优先级倒置**：项目自身评估的最大风险是“无真实业务验证、Bus factor = 1、生态空白”，而原稿把网络微优化与企业级能力放在最前。没有真实负载之前做 TLS 吞吐优化和多租户，属于过早优化。

**修订主线**：先用 Phase 0 拿到三个证据——**真实业务闭环、零 Rust 安装、崩溃可恢复**；Phase 1 补开发者体验与生态；Phase 2 做单节点生产强化；Phase 3（企业级）改为有条件启动。原 `[OPT-1]`–`[OPT-8]` 编号保留，便于逐条对照。

---

## 1. 现状核对（以代码为准）

| 原稿表述 | 代码事实 | 证据 | 判定 |
| :--- | :--- | :--- | :--- |
| 12 个标准化槽位，支持 `replace` / `add` / `intercept`，按三层组织 | 一致：`SLOTS` 共 12 项，`LAYERS = capability / policy / foundation` | `core/src/engine/registry/slots.rs:30-52` | ✅ 准确 |
| 15 种结构化事件 | 一致：`RunStarted` … `RunFailed` 共 15 个变体 | `core/src/contracts/events.rs:8-72` | ✅ 准确 |
| “三层统一评测门” | 是三层**入口**（运行门 / eval CLI / SDK evaluate）共享同一判分语义，不是三个门 | `docs/engineering/design/eval-system.md`（“三层入口”） | ⚠️ 表述需修正 |
| 整棵运行树共享预算（步数、时限、嵌套深度、Token、成本） | 4 个可消耗资源（steps / time / tokens / cost）+ `max_depth` 结构限制；原稿后文称“四维预算”，与列举项不一致 | `core/src/engine/run_loop.rs:950-956`；`docs/reference/configuration.md` | ⚠️ “四维”不准确 |
| 每步 Checkpoint + `resume_token` | 步边界、工具批次、挂起/恢复均落盘；令牌由 `RunState::resume_token` 生成 | `core/src/engine/run_loop.rs:1616-1652`；`core/src/contracts/model.rs:471` | ✅ 准确 |
| “升级原有的换行分隔 JSON 帧” | 现协议是 **4 字节大端长度 + UTF-8 JSON**，单帧上限 16 MiB；不是换行分隔 | `core/src/engine/transport/codec.rs:7-30`；`docs/reference/protocol.md:16-20` | ❌ 前提错误 |
| TLS 下 `max_in_flight=1` 队头阻塞 | Unix TLS 已有 split I/O driver（非阻塞 socket + `poll` + rustls 读写分端），生产化接入 `PluginConn`；Windows/非 Unix 退回串行；控制面在不可拆分流上仍串行 | `core/src/engine/transport/tls_split.rs:1-11`；`docs/process/known-limitations.md`（运行时） | ⚠️ 部分已解决 |
| 心跳保活与断线重连 | 插件连接：内核 `ping`/`pong` + 三语言 SDK 指数退避重连 + 内核原地 rebind 已落地；控制连接断开基座仍退出；无 session grace / `last_received_seq` / replay | `core/src/engine/transport/server.rs:540-568`；`sdk-python/agentkit/entry.py:283-302`；`sdk-java/.../AgentKit.java:177-203`；`sdk-typescript/src/entry.ts:410-428` | ⚠️ 部分已解决 |
| `request_id` 幂等键 | `CallContext.idempotency_key` 已下发（`{run_id}:{call_id}`），但插件侧没有强制去重、没有 TTL/持久化契约 | `core/src/contracts/model.rs:354`；三语言 `CallContext` | ⚠️ 契约未闭环 |
| Daemon 守护进程与 `SIGTERM` 优雅排水 | `serve` 常驻 + `SIGTERM`/`SIGINT` draining + 30s grace + stdin EOF 自退已落地 | `core/src/engine/supervisor.rs:166-214` | ✅ 已落地 |
| Python Wheel / npm / Maven 一键安装 | Python `setup.py` 构建时复制 Rust 二进制进 wheel；npm 包仍是 `private`，无平台包；Maven 无 classifier/native 打包；`release.yml` 有三平台二进制 + SBOM + cosign，但仓库无 tag、未实际发布 | `sdk-python/setup.py:30`；`sdk-typescript/package.json:4`；`sdk-java/pom.xml`；`.github/workflows/release.yml:15-37` | ⚠️ 部分 |
| “contracts 为单一类型真源” | Rust 契约是参考实现；Java/Python/TS 的模型是手工移植，靠 parity/契约测试锁定，不是代码生成 | `docs/engineering/design/eval-system.md`；`docs/engineering/testing-strategy.md` | ❌ 表述不准确 |
| “12 个槽位全部外置为进程外插件” | 槽位可外置；内置实现（`echo`、`budget`、`rbac`、`sqlite` 等）仍在核内，manifest 选择 builtin 或 plugin | `core/src/engine/registry/slots.rs`；`core/src/engine/registry/assemble.rs` | ⚠️ 表述不准确 |
| `ArcSwap` 热更新、`tenant_id`、Redis、MessagePack、UDS、Firecracker/gVisor、Web UI、A2A | 均未发现实现；PG 仅是 `sdk-python/examples/pg_state_store.py` 扩展示例，内核零 PG 依赖 | `grep -rn "tenant\|ArcSwap\|redis\|msgpack" core/src` 无命中 | ❌ 未开始 |

### 1.1 工程基线（原稿未提，但决定排期可信度）

- Rust 345 个测试（src 158 + tests 187，5 个 bench 默认 ignored，实跑 340 with `test-tls`）；Python 44、TypeScript 28、Java 40。口径见 `TODO_PLAN.md` 与 `.github/workflows/ci.yml`。
- CI 已覆盖 Rust 双 feature + clippy 双组合、三语言 SDK、真实 PostgreSQL 集成、`cargo audit` / `npm audit`、Docker 冒烟。
- 许可与合规基础已具备：Apache-2.0、`NOTICE`、`THIRD_PARTY_LICENSES.md`、CycloneDX SBOM、cosign 签名流程；缺的是实际发布与持续维护。
- 项目仍为单人维护（`git log` 全部为 kyralo），**Bus factor = 1**；这不会因功能增加而自动缓解，反而会因矩阵扩大而恶化。

### 1.2 竞争定位（方向性，对外引用前需复核）

原稿的对比表方向大体成立，但竞品能力变化快，且部分表述过强（如“协议级对等”“同进程为主”）。修订为以下方向性判断；对外材料引用前请复核版本与来源，不要当作静态事实。

| 维度 | agent-kit | LangGraph | Microsoft Agent Framework / AutoGen | OpenAI Agents SDK / Claude Agent SDK |
| :--- | :--- | :--- | :--- | :--- |
| 进程与隔离 | Rust 内核独立进程，插件可进程外 | 同进程 | 同进程为主；AutoGen 另有分布式运行时 | 同进程轻量循环 |
| 多语言 | 单 Rust 内核 + 三语言 SDK（手工 parity） | Python/JS 双实现 | .NET/Python 各自实现 | Python/TS 为主 |
| 成本与防跑飞 | 运行树共享 4 类资源 + 深度限制 | 应用层 `recursion_limit` + checkpointer | `max_turns`/终止条件 | `max_turns` |
| 挂起/恢复 | 步边界 checkpoint + `resume_token` | checkpointer + `interrupt()` 成熟 | 状态快照 | 会话历史 |
| 生态 | 早期；适配器与社区薄弱 | 庞大 | 企业生态完善 | 极简上手 |

agent-kit 的差异化不在“功能更多”，而在**故障隔离、语言中立、预算/恢复机制内建**；代价是部署形态更重、生态更早期。商业化叙事应围绕前者，而不是与 LangGraph 比生态广度。

---

## 2. 八项优化逐项评估

| 编号 | 原目标 | 现状判定 | 修订处置 | 量级估算（单人） |
| :--- | :--- | :--- | :--- | :--- |
| `[OPT-1]` | 消除 TLS 串行化，`max_in_flight > 1` | **部分已落地**（Unix）；Windows/非 Unix 仍串行；控制面在不可拆分流上串行 | 不引入 tokio；把现有 split driver 跨平台化（`mio`/`WSAPoll`），或明确 Windows 走明文/串行并写入支持矩阵；验收改为相对基线 | 2–3 周 |
| `[OPT-2]` | 心跳 + 幂等断线重连 + Checkpoint 续传 | **插件侧已落地**；控制连接无重连、无 replay、幂等未闭环 | 拆成三个子项：控制连接重连 + run reattach（最高价值）；会话宽限 + `last_received_seq` + 有界 replay；插件幂等契约。明确不做 exactly-once | 3–5 周 |
| `[OPT-3]` | 二进制帧 + 大载荷零拷贝 | 前提错误（已是长度前缀 JSON）；MessagePack/UDS/共享内存均未做 | 先基准测量；MessagePack 作为 Hello 协商的可选 codec，保留 JSON 回退；>256KB 载荷走已有 blob 溢盘/文件引用，不做跨语言共享内存；UDS 作为连接选项，不承诺 60% | 3–6 周 |
| `[OPT-4]` | 12 槽位独立令牌桶 + 三态熔断 + 生态桥接 | 未做；已有 LLM 熔断器与 `parallel_tools`，但无按槽位 bulkhead/超时旁路 | 先做 per-plugin 连接 bulkhead + 可选槽位（tracer/hooks/guardrails）超时旁路；令牌桶只用于高 QPS 槽位；A2A/LangChain 适配器拆到生态线 | 2–3 周（不含生态） |
| `[OPT-5]` | Java/TS 补齐 Anthropic/Gemini + 三端图编排 DSL | 未做；Python 已有 Anthropic/Gemini 原生适配 | 先做两语言原生适配器 + 能力矩阵/parity 测试；图编排先做 SDK 级 fan-out/fan-in helper，DSL 单列产品项、不承诺在 16 周内 | 6–10 周（适配器）；DSL 另计 8–16 周 |
| `[OPT-6]` | Daemon + 一键包发布 | **Daemon/SIGTERM 已完成**；剩 PyPI/npm/Maven 预编译包与版本握手 | 重定义为“分发与兼容”：三平台 wheel、npm 平台包、Maven classifier；SDK↔二进制协议版本握手；macOS/Windows 签名；registry 发布 | 4–6 周 |
| `[OPT-7]` | 多租户 + 强沙箱 + 分布式状态 | 均未做；且是 `product-overview.md` 明确的当前非目标 | 降级为 Phase 3 条件项；拆成三个独立项目，先做最小可行租户（`tenant_id` 贯穿 + PG RLS），强沙箱与分布式状态各自单独立项 | 30–50 周（团队级） |
| `[OPT-8]` | Web 控制台 + `ArcSwap` 热更新 | 均未做；manifest 当前一次加载、`Arc<Manifest>` 传递，无编译期/热更新层 | 热更新先做：白名单槽位 + `ArcSwap` + 审计，默认 `new_runs_only`；`next_step` 仅限 LLM 路由/安全策略；Web 控制台依赖租户/审批，单列且条件启动 | 热更新 2–3 周；Web 控制台 16–24 周 |

> 结论：即使只做 `[OPT-1]`–`[OPT-6]` 的修订版，也约 20–33 人周；原稿“16 周完成 8 项”在单人条件下不成立。

---

## 3. 技术方案修订

### 3.1 传输与帧（`[OPT-1]` / `[OPT-3]`）

**保留**：现有 `4B length + JSON` 帧是正确的基础，不要为了“二进制帧”重造协议。只有在确实需要跨连接/跨方向多路复用时，才在 Hello 阶段协商可选的二进制帧头；未协商时保持现状，保证三语言 SDK 向后兼容。

**修正**：

- 不引入 `tokio`。内核是同步 std 线程模型，异步迁移是独立的架构决策（当前非目标），不应被一个 TLS 拆分需求绑架。跨平台拆分用 `mio`/`WSAPoll` 端口现有 `tls_split` driver；做不到就在支持矩阵里明确“Windows 串行”，而不是假装全平台多路复用。
- 大载荷不走“共享内存零拷贝”。跨 Rust/Python/Java/TS 的共享内存需要统一 ABI、生命周期、安全边界与崩溃清理，收益主要是省一次 `memcpy`，不匹配工程量。优先复用已有 **blob 溢盘 + 引用**机制（`result_ref_bytes`、`engine/blobs.rs`），帧内只传引用/校验和；MessagePack 作为可选编码，先测量再立项。
- UDS 是**连接级**选项（本机安全/延迟），不是单条 10MB 消息的优化；它不能替代 blob 引用。

**验收（修订）**：

1. 先产出可复现基准：64 并发、1KB 请求、TLS vs 明文、10MB 帧、Windows/Unix 各一组。
2. TLS 多路复用吞吐 ≥ 明文多路复用的 85%，且 p99 不随 10MB 帧线性劣化；“与明文持平（误差 <5%）”不是可达目标——TLS 本身有加密/记录层开销。
3. 10MB 多模态载荷不内联进帧，走 blob 引用后帧体 <256KB。

### 3.2 断线恢复语义（`[OPT-2]`）

先把“恢复”拆成三个不同的故障域，避免用一个“自动恢复”承诺掩盖差异：

| 故障 | 当前行为 | 修订目标 | 可承诺的语义 |
| :--- | :--- | :--- | :--- |
| 插件连接闪断 | 心跳超时断开；SDK 指数退避重连；内核 rebind | 保持；补 `idempotency`/`resume_window` 能力协商 | 未派发的请求不重放；已派发的请求由插件按幂等键去重 |
| 控制连接闪断 | 基座退出（`request_loop` 结束 → shutdown） | 控制连接重连 + `agent.run` reattach（同一 run_id 继续收事件/结果） | 入口不重启即可恢复；run 状态以 Checkpoint 为准 |
| 基座进程崩溃 | 入口检测到进程退出，重建基座 | 用 `resume_token` 续跑；把“kill -9 后恢复”纳入混沌测试 | 从最近 Checkpoint 继续；已发生的副作用不保证回滚 |

**幂等契约**：协议只承诺“未确认请求 at-most-once；重放请求 at-least-once + 插件去重”。不要写“工具调用不重复执行”——对任意外部副作用（下单、发邮件、写数据库）没有插件配合就无法保证 exactly-once。在 Hello `capabilities` 中新增 `idempotent` / `resume_window_ms`，内核只对声明支持的插件重放；未声明的插件在断连时把在途调用标记为失败，由上层决定是否重试。幂等键继续用 `{run_id}:{call_id}`，插件需自行持久化去重表并设 TTL。

**replay 缓冲**：内核按连接维护有界环形缓冲（建议 15 分钟或 10k 帧，取小者），记录 `seq` 与响应；`Hello(session_id, last_received_seq)` 命中则补发，未命中则全量重建/报错。缓冲必须有内存上限，否则断连恢复会变成内存放大器。

### 3.3 背压与熔断（`[OPT-4]`）

- 12 个槽位都上令牌桶是过度设计。先做 **per-plugin 连接 bulkhead**：每连接 `max_in_flight` 已有，增加每槽位信号量、排队上限与拒绝策略；再给可选槽位（`tracer`/`hooks`/`guardrails`）加超时旁路与 WARNING/metric，保证非核心插件卡死时不阻塞 `llm`/`tools`。
- 熔断器已有 `engine/circuit.rs`（LLM 用），复用到可选槽位即可；不要为每个槽位重写一套三态机。
- LangChain 工具适配器、A2A 网关是生态工作，放在 Phase 1，不要混进“内核稳定性”验收。

**验收**：注入一个卡死 30s 的非核心插件，`llm`/`tools` 的 p99 波动 <10%；可选槽位降级产生 WARNING + metric；核心槽位失败保持 fail-closed。

### 3.4 多语言适配与编排（`[OPT-5]`）

- 目标从“100% 一致”改为 **能力矩阵 + parity 测试**：3 个 provider（OpenAI/Anthropic/Gemini）× 3 个 SDK，对固定能力集（文本、工具调用、流式、图片、reasoning/thinking、结构化输出）逐项标注支持/降级/不支持。provider 能力本身在变，“100%”不可证伪。
- Java/TS 先补 Anthropic/Gemini 原生适配器；`thinking`/`reasoning` 块用显式能力位暴露，不假设所有模型都有。
- 图编排：先做 SDK 级 `fan_out`/`fan_in`/条件路由 helper（复用现有 `delegate` 原语），再评估是否需要声明式 DSL。DSL 是产品线，不是“补齐适配器”的附属任务。

### 3.5 分发与版本兼容（`[OPT-6]`）

- Daemon 与 SIGTERM 已落地，不再重复立项。剩余工作：
  - PyPI：三平台 wheel（manylinux/macOS/Windows），wheel 内嵌对应二进制；sdist 回退到“本地 cargo 构建”并明确提示。
  - npm：`optionalDependencies` 平台包（`@agent-kit/linux-x64` 等）+ 主包运行时解析；避免 postinstall 下载（企业网络/供应链风险）。
  - Maven：`classifier` 携带各平台二进制，或独立 `agent-kit-native-*` artifact。
  - 版本握手：SDK 在 Hello 中带协议版本/最小二进制版本；不匹配给出可操作错误，而不是运行到一半失败。
  - 签名：macOS notarization、Windows Authenticode；与现有 cosign/SBOM 流程衔接。
- 验收：3 OS × 3 语言包管理器，在无 Rust 环境的干净机器上 5 分钟跑通 quickstart；版本不匹配错误信息可操作。

### 3.6 热更新与控制面（`[OPT-8]`）

- 当前 manifest 在启动时一次性校验并作为 `Arc<Manifest>` 传递，没有“编译后的 manifest”层。引入 `ArcSwap` 前先做 `CompiledManifest`（槽位装配结果、能力表、校验错误），否则热更新只是换一个 JSON，无法保证一致性。
- **热更新白名单**：`llm` 路由/权重、`tracer`、`hooks`、`guardrails` 可 `next_step` 生效；`context`、`planner`、`tools`、`memory`、`permission`、`state_store`、`sandbox` 属于结构变更，只允许 `new_runs_only`，运行中请求热更新直接拒绝并审计。原因：中途换工具/上下文/权限会破坏 tool-call 历史、检查点语义与确定性。
- **默认 `new_runs_only`**：新运行绑定新 manifest，旧运行保持旧配置；这是最安全的默认值。`next_step` 只用于紧急模型故障转移/安全护栏热修，并在事件流中记录 `ManifestHotSwapped` 审计事件（需要新增事件类型，注意事件契约测试）。
- Web 控制台（拓扑、预算燃烧、审批台、时间旅行）依赖多租户、认证授权、事件持久化与前端栈，单列 Phase 3；没有企业设计伙伴时不做。

### 3.7 多租户、强沙箱与分布式状态（`[OPT-7]`）

三者都是独立项目，不应合并在一个 4 周阶段：

1. **多租户（最小可行）**：`tenant_id` 贯穿 `RunState`、checkpoint、事件、预算树、run registry、令牌与审计；PG 表联合主键 + RLS；每个事务 `SET LOCAL app.tenant_id`，连接池归还前 reset；`resume_token_hash` 带租户维度。先做单节点多租户，不做跨节点。
2. **强沙箱**：Firecracker/gVisor 是独立运行时项目，包含镜像构建、快照池、jailer、vsock、egress proxy、DNS rebinding 防护、密钥注入。先做 gVisor（部署门槛低），Firecracker 作为 SaaS 后端；两者都需要独立的威胁模型与逃逸测试预算。
3. **分布式状态**：PG 存 checkpoint/事件，Redis 存热状态与预算账本；跨节点 `resume_token` 需要 `fencing_epoch` 拒绝旧节点写入；Redis Lua 预算授予/回收必须保持现有 `budget_grant`/`budget_reclaim` 语义；事件双写要用 outbox/幂等消费，避免 PG/Redis 不一致。当前进程内预算树是优势（无跨节点一致性问题），不要为了“分布式”提前拆掉。

**前置条件（缺一不可）**：≥2 个付费设计伙伴、独立安全评审预算、团队 ≥3 人、明确 SLA/支持成本。否则保持“单租户/单节点”定位，并在文档中写清楚。

---

## 4. 修订后的路线图

> 时间从项目启动/评审日算起，单位为周；单人全职估算，含约 30% 缓冲。若只有部分时间投入，按比例拉长。

| 阶段 | 周期 | 主题 | 交付物 | 退出条件（Gate） |
| :--- | :--- | :--- | :--- | :--- |
| **Phase 0** | 0–8 周 | 可用性证据 | 真实场景 case study；首个 Release Tag；PyPI/npm/Maven 预编译包；控制连接重连；崩溃恢复演练；基准基线 | 外部开发者无 Rust 30 分钟跑通；真实任务连续 7 天；`kill -9` 后可恢复；发布物可下载 |
| **Phase 1** | 8–20 周 | 开发者体验与生态 | Java/TS Anthropic/Gemini；能力矩阵；SDK fan-out/fan-in helper；MCP 连接池/会话关闭；成本聚合报表；插件脚手架 CLI；Windows 构建/测试 | ≥3 个外部项目在用；3 provider × 3 SDK 矩阵有测试；issue 有响应 |
| **Phase 2** | 20–32 周 | 单节点生产强化 | per-plugin bulkhead + 可选槽位旁路；PG state_store 产品化（迁移/备份/恢复）；Helm Chart；OTel TLS/gRPC sidecar；威胁模型 + 令牌轮换 + 审计异步化 | 单节点 100 并发 run；故障注入通过；SLO 文档化；安全审计无高危 |
| **Phase 3** | 32 周+（条件） | 企业级 | 多租户 + RLS；Firecracker/gVisor 沙箱；Redis/PG 分布式状态 + fencing；Web 控制台 | ≥2 付费设计伙伴；安全评审预算；团队 ≥3；跨节点故障转移测试通过 |

### Phase 0 拆解（最高优先级）

1. **P0-1 真实负载（2–3 周）**：选一个真实场景（运维排障/代码助手/文档问答），接真实模型，跑 1 周；记录成功率、成本、失败归因、人工接管次数。产出 case study，而不是 demo。
2. **P0-2 分发（3–4 周）**：打第一个 tag；三平台二进制进 PyPI/npm/Maven；版本握手；quickstart 在 3 OS 的干净环境验证。复用现有 `release.yml`，补 registry 发布 job。
3. **P0-3 可靠性（2–3 周）**：控制连接重连 + reattach；`kill -9` 基座→入口重建→`resume_token` 续跑；15s 网络闪断注入；把结果写进 `known-limitations`。
4. **P0-4 基线（1 周）**：固化 bench（当前管线 p50 27–54µs、并行 4×），补 64 并发/TLS/10MB/断连四组；后续优化必须先有 before/after。

### Phase 1 拆解（按价值排序）

1. Java/TS Anthropic/Gemini 原生适配器 + 能力矩阵（6–10 周）。
2. MCP keep-alive 连接池、`DELETE` 会话关闭、OAuth token sidecar 文档（2–3 周）。
3. 成本聚合报表（按 run/profile/tenant 维度）+ eval 结果汇总（2–3 周）。
4. 插件脚手架 CLI（规划子命令 `plugin new`，三语言模板 + 本地跑通）（2–3 周）。
5. Windows：TLS split 跨平台化或明确支持矩阵（2–3 周）。
6. SDK fan-out/fan-in helper（2–3 周）。

### Phase 2 拆解（按风险排序）

1. 威胁模型 + 远程插件认证/令牌轮换 + 审计异步化（3–4 周）。
2. per-plugin bulkhead + 可选槽位超时旁路（2–3 周）。
3. PG state_store 从示例升级为受支持后端（迁移/备份/恢复/CI）（4–6 周）。
4. Helm Chart + K8s 探针/资源限制/PDB（2–3 周）。
5. OTel TLS/gRPC 经 collector sidecar + 采样/背压（2–3 周）。

### Phase 3 拆解（条件启动）

- 多租户最小可行 6–10 周；强沙箱 12–20 周；分布式状态 12–20 周；Web 控制台 16–24 周。
- 任何一项启动前先写 ADR（架构决策记录），明确它推翻了 `product-overview.md` 的哪条“不做”，以及支持成本。

---

## 5. 风险登记

| 风险 | 概率/影响 | 缓解 | 触发/决策点 |
| :--- | :--- | :--- | :--- |
| **R1 无真实业务验证**（最大风险） | 高/高 | Phase 0 强制 case study；没有真实任务不进入 Phase 2 | Phase 0 Gate |
| **R2 Bus factor = 1** | 高/高 | 文档/ADR 已较完善；补发布自动化、运维手册、代码导览；考虑共同维护者 | 持续 |
| **R3 范围蔓延/非目标反转** | 高/中 | Phase 3 前置条件 + ADR；默认“不做”，有设计伙伴才做 | Phase 2 结束 |
| **R4 协议/版本兼容被破坏** | 中/高 | Hello 版本协商；JSON 回退；deprecation 政策；契约测试 | 每次协议变更 |
| **R5 远程插件安全** | 高/高 | 威胁模型、每插件身份、令牌轮换、沙箱、依赖审计；不要只靠“随机口令 + TLS” | Phase 2 |
| **R6 性能主张无法复现** | 中/中 | bench 进 CI；记录硬件/负载；对外只引用可复现数字 | Phase 0 |
| **R7 Windows 支持缺口** | 中/中 | CI matrix；支持矩阵；或明确“Windows 仅串行/明文” | Phase 0/1 |
| **R8 企业支持成本** | 高/高 | 只与设计伙伴做；SLA 单独定价；不承诺免费企业级 | Phase 3 |

---

## 6. 商业化交付检查清单（修订）

- [ ] **首个正式 Release Tag**：三平台二进制 + SBOM + cosign 签名 + GitHub Release（现有 workflow，补实际执行）。
- [ ] **三语言预编译包**：PyPI 三平台 wheel、npm 平台包、Maven classifier；无 Rust 环境可安装。
- [ ] **版本握手**：SDK ↔ 二进制协议版本/最小版本校验，错误信息可操作。
- [ ] **真实场景 case study**：1 个非 demo 任务，含成功率/成本/失败归因。
- [ ] **可靠性压测报告**：64 并发、TLS vs 明文、10MB 载荷、15s 断连、`kill -9` 恢复；可复现命令与硬件信息。
- [ ] **安全合规**：威胁模型、依赖审计、令牌轮换、审计日志；若发布沙箱，补逃逸/SSRF 测试。
- [ ] **文档**：3 OS 无 Rust quickstart、迁移/兼容政策、企业版前置条件、已知限制更新。
- [ ] **社区**：英文 README、贡献指南、issue/PR 模板、3 个可运行示例。
- [ ] **企业级决策**：Phase 3 前置条件评估（设计伙伴/预算/团队），不满足则明确不做。

---

## 7. 与原稿的差异（便于审阅）

1. **删除 tokio 方案**：改为跨平台 `mio`/`WSAPoll` 端口现有 split driver，或明确 Windows 串行。
2. **删除 exactly-once 承诺**：改为“未确认请求 at-most-once；重放请求 at-least-once + 插件幂等去重”。
3. **删除跨语言共享内存**：改为 blob 溢盘/文件引用 + 可选 MessagePack；UDS 仅作为连接选项。
4. **修正帧格式前提**：从“换行 JSON”改为“4B 长度前缀 JSON”；不重造基础协议。
5. **修正预算表述**：4 个可消耗资源 + `max_depth` 结构限制，不再称“四维”。
6. **修正“单一类型真源/全部外置”**：改为“Rust 契约参考实现 + 三语言手工移植 + parity 测试”；槽位“可外置”，内置实现仍在核内。
7. **重排优先级**：Phase 0 = 真实负载 + 分发 + 崩溃恢复；网络微优化（OPT-1/3）排在有真实并发证据之后。
8. **拆解企业级**：OPT-7/8 从 4 周承诺改为 Phase 3 条件项，前置条件写死；热更新先做白名单子集。
9. **补充风险与 Gate**：增加 R1–R8 风险登记与每阶段退出条件；没有 Gate 不进入下一阶段。
10. **保留原编号**：OPT-1–OPT-8 仍可逐条追溯；原稿的技术细节移入文末附录 A，作为未验证草案保留，但不再作为 16 周交付承诺。

---

## 8. 实施进展（滚动）

### 2026-12-09 · Phase 0 / P0-3（控制连接重连）已完成

- **协议**：control hello 支持 `session_id`；`hello_ack` 回 `session_id` / `resumable` / `server: { version, protocol, features }`。新增 `agent.attach`（按 `request_id`/`run_id` 补发结果与事件）与事件帧 `seq`。
- **内核**：新增 `engine/control.rs`（`ControlHub` / `ControlLink`）——Runtime 跨控制连接复用；请求按 `Envelope.id` + payload 哈希幂等；结果缓存上限 256 条；可恢复会话断开后按 `AGENT_KIT_CONTROL_GRACE_MS`（缺省 30s）等待重连。无 `session_id` 的旧客户端保持“断开即退出”。
- **SDK**：Python / Java / TypeScript 控制客户端均带稳定 `session_id`、指数退避（100ms→5s）重连，并用原请求 id + payload 重放；旧基座无 `resumable` 能力时保持 fail-fast。
- **测试**：Rust 364（实跑 358，6 个 bench ignored）；Python 46；TypeScript 30；Java 42。新增用例覆盖：同连接重复请求幂等、冲突请求拒绝、运行中断线重连不重复执行、`agent.attach` 结果/事件补发、双控制连接响应不串线、控制协议版本门禁、三语言重连复用请求 id/session id。
- **兼容性**：协议只增字段（`seq`/`session_id`/`server`/`resumable`），旧 SDK/旧基座可继续工作；`AGENT_KIT_CONTROL_GRACE_MS=0` 可恢复旧语义。
- **混沌演练（`scripts/p0/`）**：
  - `kill9_resume.py`：写工具审批挂起 → `SIGKILL` 基座 → 同 state dir 重启 → `resume_token` 恢复；PASS，工具恰好执行一次。
  - `control_blip_15s.py`：用户态 TCP 代理切断控制链路 15s → SDK 重连重放；PASS，总耗时 24.3s，模型只执行一次。插件链路不受影响；基座 30s 宽限覆盖 15s 中断。
  - `run_all.sh` 一键跑两项演练 + 基线。

### 2026-12-09 · Phase 0 / P0-4（基线）已完成

- 脚本：`scripts/p0/p0_baseline.py`；真实进程 + Python SDK/插件路径，release 构建示例：
  - 64 并发（单控制连接，明文）：约 1000–1120 rps；p50 33–46ms / p99 54–62ms。
  - 64 并发 TLS：约 1100–1290 rps；p50 37–49ms / p99 47–89ms（小样本，不承诺与明文持平）。
  - 内核侧 `bench_control_concurrency_64`：79–92ms，693–807 req/s（无 SDK 开销）。
  - 10MB 工具结果 + `result_ref_bytes=65536`：run 0.109–0.117s；第二次模型调用上下文 181 字符，工具消息 154B（未内联 10MiB）。
  - 1s 控制断连：恢复约 2.05s，`llm_calls=1`。
- 口径：64 并发是单连接多路复用，不是 64 条连接；包含 Python 开销，不是纯内核微基准。数字以脚本输出为准，`--json` 入库对比。

**Phase 0 剩余**：P0-1 真实负载（待定场景/模型供应商）、P0-2 PyPI/npm/Maven 预编译包与首个 tag。

---

## 9. 进程外 IPC / 大上下文优化评估（2026-12-13）

> 评估对象：UDS/RTT、`context_view`、blob/tmpfs、`batch_invoke`、增量历史、异步观测方案。
> 结论先行：P0-4 基线中端到端 p50 为 33–46ms，而 IPC 管线 RTT p50 为 27–54µs（占比 <0.2%）。
> 当前值得做的是 blob 目录与 state 分离、远端 tracer 异步化（均已实施）；UDS/batch/context_view
> 在现有代码上没有提案假设的收益，先不做。

### 9.1 逐条核对

| 提案项 | 代码事实 | 判断 / 处置 |
|---|---|---|
| `TCP_NODELAY`（P0） | 内核 `server.rs:669`、`tls.rs:138`、`tls_split.rs:88`；Python `entry.py:122`/`runtime.py:106`；Java `ControlClient.java:96`/`PluginRuntime.java:238`；TS `entry.ts:121`/`runtime.ts:110` 均已设置 | **已落地，无需改动** |
| UDS（P0） | 仅 TCP 监听；`Conn` 有 `Boxed` 但没有 Unix split；Windows 需命名管道；TLS 绑定 `TcpStream` | **延后**：不是“极低”。需 `Conn::Unix` + `try_clone` 拆分、三语言客户端、Windows 分支、TLS 约束；先测量再决定 |
| `context_view`（P0） | `RemotePermission::check` 只发 `{tool, side_effect, args, roles, run_id}`；guardrail 四阶段 payload 分别是 `{input}` / `{text, tool_calls}` / `{tool, arguments}` / `{tool, content, is_error}`，都不含历史；只有 hook `on_llm`/`on_context` 发完整 messages | **对 permission/guardrails 无效**；hook 投影需要只读 hook 标记，否则改写响应会截断历史。暂不做 |
| blob 64KiB + 引用（P1） | `run_loop.rs::maybe_spill` 默认 65536；`BlobStore` + `read_reference`；10MB 实测工具消息 154B、第二次上下文 181 字符 | **已落地**；本次新增 `AGENT_KIT_BLOB_DIR` 支持 tmpfs，不改 state/sqlite |
| 中间槽位透传引用、llm 自动解引用（P1） | 引用只对工具结果生效；治理槽位 payload 本来没有大载荷；llm 请求的 messages 已由增量历史控制 | **不做自动解引用**：会把大结果重新塞进模型上下文，违背 `read_reference` 按需读取的设计 |
| `batch_invoke`（P1） | guardrails 已用 scoped thread 并行；permission 顺序、hooks 顺序是语义要求；只有同连接相邻调用可合并 | **延后**：收益约 2×30µs/步，相对 p50 33ms 可忽略；短路/改写语义复杂，三端 SDK 成本高 |
| 增量历史/`msg_seq`/ack（P2） | `RemoteLlm` 已有 `history_base {id, count}`、前缀匹配、`history_miss` 全量回退；本次把同一协议接到 `RemoteContextAssembler`（`ctx:h*` 命名空间隔离） | **llm + context 已落地**；`msg_seq/last_acked` 冗余。剩余真正未解决的是 `state_store.save_run`（整 `RunState`，8MiB 上限）与 hook `on_llm/on_context` 的全量上下文 |
| 观测异步（P2） | `RemoteTracer` 原来同步 `call_timeout`（1s 超时，fail-open）；after/notify hooks 可异步，before/intercept 必须同步 | **tracer 已实施**：有界队列 + 后台线程 + 丢帧计数；hooks 异步需要显式只读/顺序语义，后续 |
| 动静分离 | rbac/rules/file/git/code_search/clock/todo/retrieval 均内置核内；外部槽位只放模型/业务工具 | **已是现状**，无新工作 |

### 9.2 本次实施

1. **`AGENT_KIT_BLOB_DIR`**（`core/src/engine/blobs.rs`）：blob 目录可与 state 分离；
   `/dev/shm/agent-kit-blobs` 只加速大载荷，sqlite/事件日志仍留在持久磁盘。新增纯函数解析测试。
2. **远端 tracer 异步化**（`core/src/engine/remote.rs`）：`span` 只入有界队列
   （`AGENT_KIT_TRACER_QUEUE`，缺省 1024），后台线程串行调用插件；满队丢最新，
   `agent_kit_tracer_dropped_total` 计数。新增慢插件测试：5000 span <200ms，`dropped > 0`。
3. **`context.assemble` 增量历史**：`ContextAssembler`/`TaskAwareAssembler` 增加带 `CallCtx`
   的默认方法；`RemoteContextAssembler` 按 `ctx.run_id` 维护 `history_base`/`history_miss`
   基准线（命名空间 `ctx:`，与 llm 缓存隔离）。三语言 SDK 在 context 分发前重建全量；
   新增 core 集成测试与 Python/TS/Java 各一条重建测试。

### 9.3 不建议现在做

- **UDS**：当前端到端 p50 33–46ms，IPC RTT 27–54µs，占比 <0.2%；UDS 的 10–20µs 收益被
  run loop/Python 开销淹没。若做，先以 Unix-only 明文、`Conn::Unix` + `try_clone` 拆分、
  Python/TS 先行验证，再评估 Java `SocketChannel` 与 Windows 命名管道。
- **`batch_invoke` / `context_view` / 自动解引用**：前提与现有协议不符（payload 已最小、
  guardrails 已并行、大载荷已引用）；先补测量再立项。
- **通用 delta**：llm 增量已落地；推广到 `context.assemble`/`hooks`/`state_store` 需要每槽位
  的缓存/改写语义与失配回退，属于独立项目。

### 9.4 真正的下一优先级

1. 远端 `state_store.save_run` 的大载荷/全量重传（长会话 + 远端后端最痛；`context` 已解决）。
2. 只读 hook 声明 + 异步观测（保留 before/intercept 同步）；hook `on_llm/on_context` 的
   全量上下文可按只读标记做投影/增量。
3. P0-2 分发（PyPI/npm/Maven + 首个 tag）；UDS 等有真实部署需求再做。

---

## 附录 A：原稿设计草案（保留，Phase 3/条件项再评审）

> 以下内容来自原稿，**未在当前阶段验证**，保留用于未来立项时参考，不构成交付承诺。若与正文冲突，以正文为准；其中的性能数字均为原稿声称值，需实测。

### A.1 二进制帧头（不采纳，保留对照）

原稿提议 28 字节定长帧头：

```text
Magic (0x414B, 2B) | Version (1B) | Flags (1B)
FrameType (1B) | Codec (1B) | Reserved (2B)
Stream ID (u64 BE, 8B)
Sequence ID (u64 BE, 8B)
Payload Length (u32 BE, 4B)
Payload (0..16 MiB)
```

- `Flags`：`0x01` `END_STREAM`、`0x02` `HIGH_PRIORITY`、`0x04` `REPLAY`、`0x08` `COMPRESSED`。
- `Stream ID`：奇数由 SDK 发起，偶数由 Core 回调发起，`0` 为连接级保活。
- `Codec`：`0x01` JSON、`0x02` MessagePack。

**不采纳原因**：当前 4B 长度前缀 JSON 已满足单连接多路复用（按请求 id 分发），跨连接/方向的 stream 语义尚未成为瓶颈；先引入新帧头会同时改动三语言 SDK、抓包工具与兼容测试，收益未经验证。若未来需要跨连接复用，再在 Hello 阶段协商，不要默认启用。

### A.2 PostgreSQL + Redis（Phase 3 草案）

- **PostgreSQL**：`ak_tenants`（配额/KMS 密钥）、`ak_run_trees`（拓扑 + 防脑裂 `fencing_epoch`）、`ak_checkpoints`（快照 + `resume_token_hash` + `consumed_at`）、`ak_run_events`（事件审计流）。所有表以 `tenant_id` 为联合主键并启用 RLS；跨节点恢复用 `UPDATE ... WHERE resume_token_hash = $1 AND consumed_at IS NULL` 做一次性原子核销。
- **Redis**：`{root_run_id}` hash tag 保证同分片；`ak:{tenant_id}:{root_run_id}:budget`（四类余额 + `frozen`）、`node:{run_id}`（子配额/租约）、`blackboard`、`inbox:{run_id}`。`delegate_async` 的授予/回收用 Lua 原子执行；跨节点接管严格递增 `fencing_epoch`，旧节点迟到写入返回 `StaleFencingEpoch`。
- **注意**：Redis 与 PG 双写需要 outbox/幂等消费；预算账本与 checkpoint 不能各自为政。先决定“谁是权威源”，再写代码。

### A.3 强隔离沙箱（Phase 3 草案）

- **双后端**：SaaS 默认 Firecracker MicroVM（原稿声称 `vmstate.bin` + `mem.bin` 快照池 <15ms 冷启动，需实测）；无虚拟化权限的私有云用 gVisor (`runsc`) + Rootless OCI。
- **cgroups v2**：1 vCPU、512MiB 内存、`memory.swap.max=0`、`pids.max=64`、只读根文件系统 + 256MB tmpfs 工作区。
- **出口代理**：默认断网；联网流量经宿主代理，阻断 RFC1918 与 `169.254.169.254`，防 SSRF/DNS Rebinding；外部 API Token 在代理边界注入，沙箱内不暴露真实密钥。
- **注意**：快照池的宿主内核/版本兼容、jailer、vsock、镜像构建与逃逸测试都是独立工程；不要把它当成一个 `sandbox` 插件的“实现细节”。

### A.4 Web 控制面与热更新（Phase 3 草案）

- **事件旁路**：内核无锁环形缓冲 → Redis Pub/Sub + PostgreSQL 异步双写 → 无状态 BFF 通过 SSE 推送。
- **三个工作台**：运行树拓扑 + 预算燃烧 + 分支 Kill Switch；高危操作审批（`RunSuspended` 队列、参数 Diff、审批后 `agent.resume`）；单步时间旅行（检查点前进/后退、从任意步骤 Fork）。
- **热更新**：`ArcSwap<CompiledManifest>`；`new_runs_only`（默认）与 `next_step`（仅 LLM 路由/安全策略）；`[slots.llm]` 加权金丝雀 + 连续失败自动熔断。
- **注意**：控制台依赖认证授权、租户隔离、事件持久化与前端栈；没有企业设计伙伴时不做，先用 CLI + SSE 满足内部运维。
