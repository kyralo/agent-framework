# 关键设计决策（ADR 摘要）

> 读者：要理解"为什么这样设计"的维护者与架构评审者。
> 每条决策记录：背景 → 决策 → 代价/权衡。细节实现见 [engineering](../engineering/code-architecture.md)。

## AD-1 机制在引擎，策略在扩展

- **背景**：Agent 框架常见两种失败——机制缺失（没有预算/审计/取消，跑飞无人知）与机制过死（把某种模型/工具/权限写死在内核）。
- **决策**：预算树、检查点、取消、权限裁决执行、事件、评测门做进 Rust 内核；模型、工具、上下文策略、记忆、规划器、权限策略内容、Hook、Guardrail 全部走 12 个槽位以进程外插件接入。
- **代价**：跨进程调用有延迟与序列化成本；管线协议需要版本化（`protocol_version`）。

## AD-2 显式状态机而非隐式循环

- **背景**：while 循环式 Agent 出错时不知道死在哪一步，也无法恢复。
- **决策**：`run_loop::drive()` 是显式状态机（AwaitModel → run_tools → done/suspended/failed），**每次迁移存一次检查点**；恢复 = 加载 RunState + 剩余预算重建 Budget。
- **代价**：状态序列化 schema 需要向后兼容；好处是 `inspect` 回放与挂起恢复天然成立。

## AD-3 进程边界：入口 / 基座 / 插件三段

- **背景**：入口（产品进程）与 Agent 基座生命周期不同：基座要能独立升级、崩溃隔离；插件（用户的 Python 模型适配器）不能拖垮基座。
- **决策**：入口进程经 **TCP JSON 帧**（控制通道）驱动基座；插件经**第二条 TCP 管线**接入槽位；MCP server 由基座 stdio 拉起。帧协议带 `deadline_ms`、幂等键、多路复用。
- **代价**：两套协议要文档化（[protocol](../reference/protocol.md)）；本地回环 TCP 延迟约 0.1-0.3ms/帧，换来的是崩溃隔离与语言自由。

## AD-4 12 槽位 registry + manifest 一次性校验

- **背景**：扩展点散乱（环境变量、代码注册、配置文件混用）时，"装了什么、降级到什么"无法回答。
- **决策**：12 个槽位（capability: llm/tools/context/memory/planner；policy: permission/hooks/guardrails/tracer/evals；foundation: state_store/sandbox）全部走 manifest 声明；`validate` 一次性报出**全部**问题（未知槽位、重复命名模型、保留名、MCP 参数类型……），装配期决定降级还是失败。
- **代价**：manifest schema 是公共契约，演进要保守；换来的是"装了什么"一眼可查 + 测试锚定文档。

## AD-5 失败语义显式三分

- **背景**：插件挂了怎么办？含糊的降级策略是生产事故源。
- **决策**：每个槽位声明固定语义——**fail-open**（context/tracer/hooks：降级内置继续跑）、**fail-closed**（permission/evals/state_store：拒绝执行）、**错误透传**（planner/memory：把错误给模型决策）。required/fallback 由 manifest 附加声明。
- **代价**：语义不可用户自定义；换来的是行为可预测、文档可承诺。

## AD-6 整棵运行树共享一棵预算树

- **背景**：子运行若各自持预算，父运行无法约束总体成本；若只有父预算，子运行无法独立限额。
- **决策**：`Budget`（剩余步数 Arc + 时限 + **组合取消标记 Vec**）随 `Parent` 克隆沿树传播，子运行扣同一份；`profile.max_steps` 在共享预算之上叠加每层上限。
- **代价**：取消/步数是协作式（步骤边界生效），已开始的工具调用不中断——这是文档明示的语义而非缺陷。

## AD-7 取消标记组合（Vec）而非替换

- **背景**：嵌套异步委派（root→d-1→d-2）时，替换语义会丢祖先标记——cancel d-1 后 d-2 继续跑（历史缺陷，有变异测试锁定）。
- **决策**：`Budget.with_cancel` **叠加**标记；`exhausted()` 检查任一置位。handle 级取消经 `delegate_result {cancel:true}` 置位，子树到点全停。
- **代价**：无。这是从缺陷里长出来的决策，测试 `nested_async_delegate_cancel_propagates_to_grandchildren` 锚定。

## AD-8 异步委派：进程内尽力而为

- **背景**：跨进程任务队列（Celery 式）能持久化但复杂度陡增；同步 delegate 又阻塞父运行。
- **决策**：异步委派 = 基座进程内独立线程 + 注册表（handle → 状态/答案，上限 256 按创建序淘汰）；条目持久化落 scratch，重启后中断子运行转挂起、经 `agent.resume` 续跑；未完成的子运行在进程退出时被放弃（draining 最多等 30s）。
- **代价**：重启丢状态——文档诚实标注"尽力而为"；跨进程持久化队列在 [roadmap](roadmap.md)。

## AD-9 评测三层一语义

- **背景**：评测逻辑分散在 CLI/SDK/运行门三处，语义漂移（Python 判 pass、Java 判 fail）是回归事故源。
- **决策**：规则前缀（exact/starts/ends/contains + `judge:`）与空白语义（只 trim 实际输出、期望值按字面）在**内核 evaluator** 定义一次；CLI、三语言 SDK、运行门全部对齐并有交叉测试锁定（`how` 报实际匹配前缀，未知前缀报 contains）。
- **代价**：SDK 侧判分逻辑是内核语义的手工移植，靠 parity 测试维持同步。

## AD-10 文档即契约

- **背景**：文档腐化（声称 ✅ 但实现缺失、断链、槽位表漂移）在快速迭代中必然发生。
- **决策**：CI 里跑 `docs_it`：文档引用的每条 `agent-kit <子命令>` 必须存在于二进制 usage；所有相对链接必须可解析；interfaces.md 槽位表必须与 `slots::SLOTS` 逐行一致。
- **代价**：改协议/槽位必须同步文档；换来的是文档可信。

## AD-11 沙箱默认 deny，能力可见即可用

- **背景**：`run_command` 类工具默认开放等于把 shell 交给模型。
- **决策**：sandbox 槽位默认 `deny`（不注册 run_command——"看不见即不可用"）；`local` 内置或插件沙箱在位时才注册，git 命令经沙箱路由，文件三件套以工作区路径约束为边界（并在装配日志里如实声明覆盖面）。
- **代价**：默认配置下编码能力受限；安全默认值优先。

## AD-12 测试钩子走显式 feature

- **背景**：spawn 失败路径无法稳定触发，需要测试注入点；但注入点出现在生产 API 是攻击面。
- **决策**：`test-hooks` Cargo feature（默认关闭）承载 `force_next_spawn_failure`，CI 经 `--all-features` 开启，默认与 release 构建编译期移除；guard `#[must_use]` 防止注入静默失效。
- **代价**：CI 要跑两种 feature 组合（已配）；换来的是生产 API 干净。
