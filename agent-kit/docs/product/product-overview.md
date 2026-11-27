# 产品概览

> 读者：评估是否采用 agent-kit 的技术决策者、产品经理。
> 代码是唯一事实来源——本文描述的能力与 [功能清单](feature-matrix.md) 均可在仓库中验证。

## agent-kit 是什么

agent-kit 是一个**生产导向的 Agent 基座（skeleton）**：Rust 内核把"Agent 必须有的机制"做进引擎——预算、权限、检查点、事件、取消、挂起恢复、评测门——把"每个业务不同的策略"留给扩展：模型、工具、上下文策略、记忆、规划器都通过 **12 个槽位** 以进程外插件方式接入（Java / Python / TypeScript 三语言 SDK 对等）。

一句话：**机制在引擎，策略在扩展**。

## 解决什么问题

直接用 LangChain / 自拼脚本搭 Agent 时，这些问题通常要每个团队重踩一遍：

| 问题 | agent-kit 的机制 |
|---|---|
| Agent 跑飞、成本失控 | 整棵运行树共享一棵**预算树**（步数 + 时限），子运行扣同一份 |
| Agent 不可信、工具乱用 | 权限策略按 side_effect 分级裁决（Allow/Deny/Ask），危险操作走人工审批（挂起/恢复） |
| 出问题无法排查 | 每步迁移存检查点；15 种结构化事件；`agent-kit inspect` 回放会话、`attribute` 按运行归因 |
| 模型/工具绑定死 | 12 个槽位 + manifest 校验，替换模型或工具不改引擎代码 |
| 长任务中断即丢 | 挂起/恢复带 resume_token；检查点文件后端按消息级增量追加 |
| 无法回归 | `profile.eval` 运行门、`agent-kit eval` CLI、三语言 SDK `evaluate()`——三层同一套判分语义 |

## 目标用户

1. **要自建 Agent 平台的团队**——拿内核 + 槽位契约，把自己的模型网关、工具集、权限体系插进来。
2. **要把 Agent 推上生产的工程团队**——预算、审批、审计、评测门开箱即用。
3. **多语言环境**——入口进程（Java/Python/TS）与 Rust 基座经 TCP JSON 帧解耦，插件用任意 SDK 语言写。

## 核心场景

- **Coding Agent**：内置文件三件套（file_read/file_edit/file_write，工作区路径约束）+ git 三件套 + code_search；git 命令经沙箱执行。
- **带人工审批的运维 Agent**：危险命令 `run_command` 触发 Ask → 运行挂起 → 入口 `resume(approve)` 决定放行。
- **多 Agent 协作**：`delegate`（同步/异步）+ `team_note_write/read`（共享黑板 + 私有收件箱）；父运行可取消子树。
- **流水线回归门**：`eval.require_pass = true` 让评测未通过的 run 直接失败，接进 CI。

## 接入与部署形态

| 形态 | 适用 | 形态要点 | 开销/边界 |
|---|---|---|---|
| Rust 薄模式 | 批量任务、CI、只需内置工具 | `agent-kit run "<prompt>" --manifest manifest.minimal.json`，无插件进程 | 最低开销；只有内置实现，无业务模型/工具 |
| SDK 入口 + 基座子进程（默认） | 业务应用、需要自定义模型/工具/策略 | Python/Java/TS 入口拉起 `agent-kit serve`，经控制连接下发 run、经插件管线回调扩展 | 每进程一次跨进程跳（实测微秒级）；崩溃隔离、语言无关 |
| 长驻 `serve` + 控制客户端 | 多运行、容器化、指标/审计 | `agent-kit serve` + `AGENT_KIT_TOKEN`（网络部署加 TLS）；`/metrics`、`/healthz`、审计日志 | 普通 TCP 与 Unix TLS 控制连接支持并发 run + cancel（无法拆分的流仍串行，已知限制）；水平扩展需多实例 + 外部状态后端 |
| MCP HTTP 工具 | 接外部工具生态、不想写插件 | `tools.builtin = "mcp"` + `config.url`（Streamable HTTP） | 非回环强制 HTTPS + token；每请求一条连接 |

**不做进程内 FFI 嵌入**：引擎是 Rust、扩展是三语言，进程内嵌入会破坏崩溃隔离与语言中立，也把 SDK 与引擎 ABI 绑死。延迟敏感且无需扩展的场景走 Rust 薄模式；需要扩展时接受一次本机回环跳（实测 p50 27–54 µs + 序列化，见 [benchmarks](../reference/benchmarks.md)）。发行物：Python wheel 内嵌基座二进制；Maven/npm 平台包仍在 roadmap。

## 设计原则

1. **机制与策略分离**——引擎做预算/取消/检查点/权限裁决的"执行"，策略内容来自 manifest 或扩展。
2. **失败语义显式**——槽位装配期就声明 fail-open（context/tracer/hooks 降级内置）还是 fail-closed（permission/guardrails/evals/state_store 报错），绝不静默。
3. **进程边界清晰**——入口进程 / 基座进程 / 插件进程三段解耦；基座崩溃不影响入口，插件崩溃按槽位语义降级。
4. **文档即契约**——CI 强制文档中的命令、链接、槽位表与实现一致（见 [测试策略](../engineering/testing-strategy.md)）。
5. **尽力而为的诚实声明**——异步委派是后台子任务，进程退出时未完成的子运行被放弃（委派条目已持久化，重启后中断子运行可经 resume 续跑）；这类限制写进文档而不是藏起来（见 [已知限制](../process/known-limitations.md)）。

## 不做什么（边界）

- 不内置具体商业模型适配（SDK 提供 OpenAI 适配器，Python 另附 Anthropic/Gemini 原生参考实现；模型接入经 llm 槽位扩展）。
- 不做分布式多机编排——单基座进程内多 Agent；跨进程 agent 寻址在路线图（见 [roadmap](../planning/roadmap.md)）。
- 不提供 Web UI——前端是契约（Frontend trait），CLI 是默认实现。
- 多租户数据隔离不在内核——TLS（`AGENT_KIT_TLS_CERT/KEY`）与多令牌（`AGENT_KIT_TOKENS`）提供传输与认证防护；租户间隔离在路线图。

## 下一步

- 5 分钟跑通：[quickstart](../getting-started/quickstart.md)
- 功能全景：[feature-matrix](feature-matrix.md)
- 为什么这样设计：[design-decisions](../planning/design-decisions.md)
