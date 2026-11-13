# 已知限制与未决项

> 诚实清单。每条标注：影响、缓解、去向（修复路线或永久边界）。
> 与 [roadmap](../planning/roadmap.md) 的区别：roadmap 是"要做"，本文是"现状如此，用前须知"。

## 运行时

| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| 异步 delegate 内存态 | 进程重启丢 handle/答案 | draining 30s + 文档明示尽力而为 | roadmap：注册表落 state_store |
| 取消是协作式 | 已开始的工具调用不中断 | 本地工具有硬超时；远端有 deadline | 永久边界（文档语义） |
| 单基座进程 | 无多机编排/水平扩展 | — | roadmap P3：跨进程 agent |
| `AGENT_KIT_TOKEN` 共享令牌 | 无 per-connection 认证/TLS | 部署在内网/回环 | roadmap P1：TLS/认证增强 |

## 存储

| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| 远端 state_store 模式下 blob GC 跳过 | 溢盘文件可能累积 | 装配日志告警 | roadmap P1 |
| file 工具路径约束是词法的 | 工作区内符号链接可逃逸 | 部署时控制工作区内容 | roadmap P1：canonicalize |
| team_notes 写锁是进程内的 | 多进程共享远端 state_store 时 RMW 竞态 | 单基座进程部署即无此问题 | 永久边界（随跨进程 agent 再评估） |

## 评测

| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| eval CLI judge 用全局主模型，运行门用 profile 模型 | 两处结果不可直接对比 | eval_cli.rs 文档注明 | 可选：CLI 支持 --profile judge 路由 |
| judge 自评偏差 | 被评模型自己评自己 | 提供强模型做 judge（扩展） | 永久边界（LLM-as-judge 固有） |

## 工程

| 限制 | 影响 | 缓解 | 去向 |
|---|---|---|---|
| `#[must_use]` 可被 `let _ =` 绕过 | 钩子注入静默失效（仅测试受影响） | 测试内绑定 + 文档 | 永久边界（Rust 语义） |
| 默认 features 下 spawn 失败用例不编译 | release 测试计数与 TODO 基线差 1 | TODO/README 注明构建条件 | 永久边界（feature 门控即目的） |
| SDK 判分是内核语义的手工移植 | 三处手工同步 | parity 测试锁定 | 永久边界（跨语言无共享实现） |
| MCP 工具名不加前缀 | 多个 MCP server 暴露同名工具、或与内置工具同名时 `ToolRegistry::register` 报错（装配失败） | 单 server 部署；部署前确保工具名唯一 | 若需求触发再加 `<server>__` 前缀选项 |
| 非 LLM 远端槽位无重试/熔断 | tools/permission/hooks/state_store 等插件僵死时每次调用等满超时 | llm 有熔断+重试；其余靠 deadline 快速失败 | 需求触发：熔断器推广到全部槽位 |
| LocalSandbox 非隔离沙箱 | `local` 只做超时/输出上限，无文件系统/网络隔离 | 文档明示仅供本机可信命令；不可信代码接沙箱扩展 | 永久边界（沙箱强度取决于扩展实现） |
| workdir 覆盖是进程级全局 | 同进程先后构建多个 Runtime 时，最后配置的 workdir 对全部 file/coding/run_command(local) 生效 | 单基座进程单 Runtime 的部署形态；测试用 thread_local 覆盖隔离 | 出现多 Runtime 嵌入需求时改为 per-Runtime 字段 |
| run_command 工作区仅 local 沙箱前置 cd | 远端沙箱扩展不注入 cd——命令在插件定义的目录语义下执行 | 远端插件文档需声明其工作区语义 | 由远端沙箱契约演进 |
