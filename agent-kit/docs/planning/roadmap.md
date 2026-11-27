# 路线图

> 状态口径与 [feature-matrix](../product/feature-matrix.md) 一致。已完成项的验证基线见 [TODO_PLAN](../../TODO_PLAN.md)（仓库根）。

## 已落地（基线）

- 引擎内核：ReAct 状态机 + 检查点 + 预算树 + 挂起恢复 + 评审门 + 评测门
- 12 槽位全接通（进程外插件，三语言 SDK 对等）
- 多 Agent 原语：同步/异步 delegate、handle 级取消（组合标记沿树传播）、团队黑板 + 私有收件箱
- 每 profile 模型路由（`profile.llm` 命名模型，装配期回退显式 WARNING）
- 跨 run 会话历史（`continue_session` + `SessionSnapshot`；in_memory/file/sqlite 内置）
- 评测三层一语义（运行门 / eval CLI / SDK evaluate，`judge:` LLM-as-judge）
- 可观测：15 种结构化事件、inspect 回放、attribute 归因、Prometheus 指标
- 工程质量：Rust 344 测试（`--all-features --features test-tls` 实跑 339 + 5 bench ignored）、Python 43（含 PG 可选 1）/ TS 28（含 TLS 插件 1）/ Java 39（含 TLS 插件 1），clippy 双 feature 组合门禁，文档契约测试（事件数/事件名/控制方法表断言）

## 近期（P1，需求触发即启动）

| 项 | 说明 | 依赖 |
|---|---|---|
| ~~远端 state_store 的 blob GC~~ ✅ 已落地 | 引用日志（本地 sqlite blob_refs 表）+ TTL（AGENT_KIT_BLOB_TTL_MS，缺省 7 天）——R16 起全后端接线 + 周期回收（AGENT_KIT_BLOB_GC_INTERVAL_SECS）+ 空日志保护 | 无 |
| ~~file 工具符号链接边界~~ ✅ 已落地 | 目标路径 canonicalize 最深已存在祖先 + 规范化前缀断言——符号链接逃逸直接拒绝（测试锚定） | 无 |
| ~~异步委派持久化~~ ✅ 已落地 | 委派条目落 scratch（__delegate_registry）；重启恢复：中断子运行转挂起（合成 nonce）→ 标准 agent.resume 续跑 | 无 |
| ~~TLS / 连接认证增强~~ ✅ 已落地（P1 提前完成） | TLS：AGENT_KIT_TLS_CERT/KEY（rustls，控制 + 插件连接；Unix 插件连接经 split I/O driver 多路复用，非 Unix 退回串行）；认证：AGENT_KIT_TOKENS 多令牌集合。插件心跳/重连已落地；多租户数据隔离仍路线图 | 无 |

## 中期（P2，多 Agent 深化，详见 [multi-agent 路线图](../architecture/multi-agent.md)）

| 项 | 说明 |
|---|---|
| ~~运行注册表通用化~~ ✅ 已落地 | engine `RunRegistry` + 控制面 `agent.list_runs` + 三语言 SDK `listRuns()`；挂起运行保留可寻址 |
| ~~delegate_to~~ ✅ 对话往返已落地 | 收件箱自动投递（见上）+ `budget_grant` 预算再协商；专用 delegate_to 工具按需再加 |
| ~~对等通信~~ ✅ 已落地（收件箱即通道） | 任意运行 → 任意活跃 run_id 的定向消息 + 自动投递；低延迟二进制通道仍路线图 |
| ~~跨 agent 预算再协商~~ ✅ 已落地（授予方向） | `budget_grant`：父从自己剩余转入异步子预算——回收方向仍路线图 |

## 远期（P3，需求触发）

- 跨进程 agent（方案 A：inbox 落共享存储——远端 state_store 下收件箱/通道已跨进程可用；方案 B：独立 agent 服务进程）
- ~~typed channels~~ ✅ 已落地（`channel_write/read`：schema 校验 + replace/append/merge）
- 前端契约的多实现（Web UI 经 Frontend trait 接入）
- 管线二进制编码（大负载压缩，当前 JSON 帧）
- ~~预算回收方向~~ ✅ 已落地（`budget_reclaim`：父回收子未使用余额，与授予对称）

## 明确不做

见 [product-overview 边界](../product/product-overview.md#不做什么边界)。
