# 多 Agent 协作：现状、方案评估与路线图

> 本文评估"在消息管线模块补充 Agent 管线以开发多 Agent 协作"的方案，并给出推荐路径。
> 分层宪法不变：机制归引擎、策略归扩展；TCP 协议只在必要时升级（协议版本化）。

## 现状盘点（已落地的协作原语）

| 原语 | 实现 | 语义 |
| --- | --- | --- |
| 递归委派 | `delegate(profile, input)` | 同步阻塞：子运行独立上下文/角色，只回最终答案；Ask 在子运行即拒（防阻塞） |
| 异步委派 | `delegate(..., async = true)` | 子运行在独立线程驱动**同一棵预算树**，立即返回 handle；`delegate_result` 轮询；事件 `delegate_started` |
| 预算护栏 | 树共享 Budget + max_depth + max_steps | 成本爆炸的硬顶：父/子/异步子全部扣同一原子 |
| 共享黑板 | `team_note_write/read`（会话级） | 版本 CAS + 100 条上限；`to` 定向收件人 / `for` 过滤（广播 + 定向消息雏形） |
| 全链路可观测 | 事件总线 | 所有事件带 run_id/parent_run_id；控制连接实时推送；attribute/inspect 回放 |
| 进程级排空 | ASYNC_RUNNING 计数 | serve_base draining 同时等待控制在途任务与后台异步子运行 |

**缺失清单（按依赖顺序，全部已落地）**：① 运行实例身份/寻址 ✅（`RunRegistry` + `agent.list_runs`）；
② 对等通信 ✅（收件箱定向消息 + 自动投递）；③ 每 profile 模型路由 ✅（`profile.llm`）；
④ typed 状态通道 ✅（`channel_write/read`）；⑤ 跨 agent 取消与预算再协商 ✅（handle 级联取消 + `budget_grant` 授予方向）。

## 方案评估：三条路径

### 方案 A：TCP 协议层加"Agent 管线"

在消息管线里新增 `role = "agent"` 连接与 Agent ID 寻址帧，agent 作为一等网络实体互发消息。

- ✅ 理论上支持跨进程、跨机的分布式 agent。
- ❌ **协议 v2**：三语言 SDK 全部重写握手/分发/测试；破坏性变更触发 protocol_version 升级。
- ❌ 把多 agent **语义**耦合进传输层——违背"机制归引擎、策略归扩展"：agent 编排是策略。
- ❌ 现有槽位管线（kernel↔extension）与 agent 通信（agent↔agent）生命周期不同：前者跟随 Runtime，后者需要长驻 agent 实例与邮箱，硬塞一条管线会让两者互相掣肘。
- ❌ 多数场景（单机多 agent 协作）根本不需要跨机网络——子进程隔离已经由进程模型提供。

**结论：不推荐作为第一步。**

### 方案 B：内核 run 层"运行注册表 + 命名消息"（推荐）

在内核里把"agent = profile 的运行实例"做成一等公民，传输层零改动：

1. **运行注册表**（已落地雏形）：`AsyncDelegateRegistry` 已是 handle→状态/答案的注册表；
   扩展为通用 `RunRegistry`：活跃运行（含同步/异步/挂起）按 handle 可查询、可列举
   （`agent.status` 已有雏形）。
2. **命名 inbox**：每个运行实例一个收件队列；`team_note_write` 的 `to` 升级为投递到
   目标运行的 inbox（而非共享板），`team_note_read` 从自己的 inbox 消费——定向消息从
   "过滤过的共享板"升级为"真正的信箱"，语义清晰且实现只是换存储位置。
3. **delegate 增强**：`delegate` 已支持按 profile 寻址（静态 agent 定义）与
   `async`（✅ 已落地，经 `delegate_result` 轮询/取消）；agent 间对话往返已由收件箱
   自动投递实现（发消息 → 目标下一组装周期看到 → 定向回复）；`await`/超时参数仍路线图。
4. **每 profile 模型**（✅ 已落地）：`profile.llm` 按命名模型路由。
5. **跨 agent 取消/预算**：树预算已覆盖同步树；异步子运行挂到父的 Budget 上（✅）；
   取消经 handle 级联 ✅ 已落地（组合标记沿树传播，嵌套异步同样到点即停）；跨 agent 预算再协商（授予方向）✅ `budget_grant` 已落地。

- ✅ 协议零改动、SDK 零改动（工具与事件即接口）。
- ✅ 与"防污染隔离"正交：寻址/收件是机制，谁该收到什么消息是策略。
- ⚠️ 局限：单基座进程内——跨进程/跨机 agent 需要方案 A 或把 inbox 落到共享存储。

**结论：推荐。运行注册表、inbox 投递与 agent 间对话往返均已落地。**

### 方案 C：黑板升级为 typed channels

LangGraph 式状态通道：黑板条目带 schema 与 reducer（合并语义），读写经 schema 校验。

- ✅ 结构化协作状态，模型误用更少；reducer 让并发写有确定合并语义（现在是 CAS 整板替换）。
- ❌ schema 定义是额外的清单语言；模型生成符合 schema 的 JSON 并不稳定。
- ❌ 与 64KiB/100 条的轻量定位冲突——typed channels 适合"大状态"，黑板适合"便签"。

**结论：等真实场景出现再做；优先把 inbox 做出来（方案 B-2），typed channels 作为收件箱的载荷校验可选叠加。**

## 路线图

| 阶段 | 内容 | 状态 |
| --- | --- | --- |
| 1 | 异步委派 + handle 注册表 + delegate_result + delegate_started 事件（会话/角色/深度与同步完全同语义） | ✅ 已落地 |
| 1 | 定向消息（to/for） | ✅ 已落地 |
| 1 | 每 profile 模型路由（profile.llm） | ✅ 已落地 |
| 1 | 进程级排空（draining 计入异步子运行） | ✅ 已落地 |
| 2 | 运行注册表通用化（列举活跃运行、按 run_id 寻址） | ✅ 已落地：engine `RunRegistry` + 控制面 `agent.list_runs` + SDK `listRuns()`；挂起运行保留可寻址 |
| 2 | inbox 投递（to → 目标运行收件队列） | ✅ 已落地：定向条目进收件人私有收件箱（不占共享板上限），`for` 读广播+收件箱 |
| 2 | delegate 对已运行实例的对话往返（delegate_to） | ✅ 已落地（收件箱自动投递）：to=<run_id> 在目标下一组装周期注入 `[inbox]` 消息（消费即清除），目标经黑板回复；专用工具按需再加 |
| 2 | handle 级取消（Budget 携带**组合** cancel 标记沿树传播，嵌套异步子委派同样到点即停） | ✅ 已落地；跨 agent 预算再协商在路线图 |
| 3 | 跨进程 agent（方案 A 或 inbox 落共享存储） | 需求触发 |
| 3 | typed channels（schema + reducer） | 需求触发 |

## 与主流框架对位

| 维度 | agent-kit | Claude Code Task | LangGraph | Codex CLI |
| --- | --- | --- | --- | --- |
| 委派 | 同步/异步 + profile 寻址 | 同步 + subagent 定义 | 图节点 + handoff | 无原生 |
| 通信 | 黑板 + 私有收件箱（已落地） | 共享文件系统 | typed state channels | 无 |
| 每 agent 模型 | ✅ profile.llm | ✅ | ✅ | ❌ |
| 预算护栏 | 树共享（独有强项） | 无 | 无内置 | 沙箱限额 |
| 跨语言 | ✅ 管线 | ❌ | ❌ | ❌ |
| 可观测 | 事件全链路回放 | Task 进度 | per-node streaming | 会话日志 |
| 人在环 | Ask 审批 + 挂起恢复 | 权限询问 | interrupt() | 审批 |

结论：同步树型委派象限内与 Claude Code Task 同构且多了跨语言与树预算；对 LangGraph 的差距集中在
typed channels/interrupt-resume/异步原生——inbox 与 typed channels 路线（方案 B/C）分别对应补齐，
不需要先动 TCP 协议。
