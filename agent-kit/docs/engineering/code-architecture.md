# 代码架构总览

> 读者：维护者与代码评审者。逐模块的详细设计在 [design/](design/run-loop.md)。
> 本文与 [architecture/architecture.md](../architecture/architecture.md)（机制 vs 策略的分层叙事）互补：这里讲**代码事实**——模块、进程、数据结构与图。

## 系统架构图

![agent-kit 系统架构](diagrams/system-architecture.svg)

交互版（可缩放/检索/追踪关系）：[system-architecture.html](diagrams/system-architecture.html)

## 功能图组

三张按功能视角重绘的图（模块架构 / 运行时序 / 功能流程）：

- [功能模块架构](diagrams/functional/functional-modules.svg) · [功能时序](diagrams/functional/functional-sequence.svg) · [功能流程](diagrams/functional/functional-flow.svg)
- 连续阅读：[functional-overview.html](diagrams/functional/functional-overview.html)（内联同一份 SVG）
- 文件说明与再生命令：[functional/README.md](diagrams/functional/README.md)

三个进程域：

| 进程域 | 内容 | 生命周期 |
|---|---|---|
| **入口进程** | CLI（`agent-kit run/eval/...`）或三语言 SDK 的 `AgentKit` | 用户进程 |
| **基座进程** | `agent-kit serve`：transport + run_loop + registry + guard + bus + toolreg + state | SDK 拉起 / CLI 直启 |
| **插件进程** | PluginRuntime（Java/Py/TS 实现 SPI）+ MCP server（stdio） | 基座拉起/等待接入 |

入口 ↔ 基座走**控制通道**（`agent.run/resume/status/scratch_*/shutdown`）；插件 ↔ 基座走**插件管线**（12 槽位方法）。两条通道共用一套帧协议（[pipeline-protocol](design/pipeline-protocol.md)）。

## 模块地图（core/src）

```
lib.rs                    ── 导出公共 API
main.rs                   ── CLI：validate/run/serve/inspect/attribute/eval
error.rs                  ── AgentError / Result
contracts/                ── 契约层（trait 定义，引擎只依赖这些）
  ├── llm.rs  model.rs      LlmProvider / Message / ToolCall / LlmRequest
  ├── tool.rs               Tool / ToolSpec / ToolResult / SideEffect
  ├── context.rs            ContextAssembler / TaskAwareAssembler
  ├── permission.rs         PermissionPolicy / Decision
  ├── hooks.rs              Hook（六类挂点）
  ├── memory.rs planner.rs  MemoryStore / Planner
  ├── evals.rs              Evaluator / EvalReport
  ├── sandbox.rs            Sandbox / ExecOutput
  ├── state_store.rs        StateStore / Checkpoint
  ├── tracer.rs frontend.rs events.rs
defaults/                 ── 内置实现（每槽位至少一个）
  ├── llm.rs(EchoLlm) tools.rs(时钟/文件三件套注册入口) context.rs(budget/simple/layered)
  ├── permission.rs(read_only/rbac) sandbox.rs(deny/local) state_store.rs(sqlite/file/memory)
  ├── evals.rs(ContainsEvaluator) hooks.rs(memory.rs planner.rs tracer.rs frontend.rs)
engine/                   ── 引擎机制
  ├── run_loop.rs(1500+ 行)  状态机 + 委派 + 门 + 挂起恢复 + DelegateRegistry + RunRegistry（活跃运行列举）
  ├── guard.rs              Budget（组合取消标记）/ check_step / tool_allowed
  ├── registry/
  │   ├── manifest.rs(774)  清单解析 + 一次性校验 + fallback/required 语义
  │   ├── slots.rs          12 槽位定义（cardinality/modes/builtins/wired）
  │   └── assemble.rs(524)  Runtime 装配（命名模型/降级链/沙箱路由/事件持久化）
  ├── transport/            TCP 帧层：codec（length-prefix JSON）/ envelope / server（多路复用）
  ├── remote.rs(867)        11 个远端槽位代理 + RemoteHook 合并语义
  ├── team_notes.rs         黑板（写入锁 + CAS）+ 私有收件箱
  ├── mcp.rs(414)           MCP stdio 客户端（PendingMap 按 id 多路复用）
  ├── coding.rs files.rs    git 三件套（沙箱路由/sh_quote）+ 文件三件套（路径约束）
  ├── exec.rs               run_command（仅沙箱在位时注册）
  ├── memory/ retrieval.rs  用户记忆 + 会话 RAG（中文分块）
  ├── skills.rs todos.rs    Skills 目录扫描 + 待办板
  ├── state.rs blobs.rs     StateManager（检查点/草稿区/事件）+ 溢盘 BlobStore
  ├── supervisor.rs         serve_base：双通道 + SIGTERM draining（等异步子运行 ≤30s）
  ├── metrics.rs events.rs  Prometheus 指标 + 事件持久化订阅
  ├── circuit.rs            插件熔断
  └── experience.rs         运行复盘→经验沉淀
eval_cli.rs(354)          ── eval 命令（Pass@k/Pass^k + judge）
```

## 装配数据流（Runtime 构建）

```
Manifest.parse(json|toml)
  → validate()          一次性报全部错误（未知槽位/重复命名模型/保留名/参数类型…）
  → Runtime::build()
      ├─ llm 主模型（RemoteLlm 降级链 fallback_to + builtin 尾巴）
      ├─ llm_models 命名模型表（profile.llm 路由；未连接 → 指名 WARNING）
      ├─ builtin_llm（profile.llm="builtin" 显式选内置 echo）
      ├─ 逐槽位：connected()? → Remote 代理（llm：超时/重试/熔断/增量历史；其余槽位：超时）
      │          └─ missing()? → required/fail 报错，否则降级内置 + WARNING
      ├─ tools 注册：内置 + delegate/delegate_result + team_note + eval 门用 evaluator
      ├─ sandbox 在位 → run_command + coding git 沙箱路由（装配日志如实声明覆盖面）
      └─ state（sqlite/file/memory）+ BlobStore GC 后台线程 + 事件持久化订阅
```

`Runtime` 是Clone 的值容器（`Arc` 字段）：`llm` / `llm_models` / `builtin_llm` / `tools` / `context` / `policy` / `hooks` / `memory` / `planner` / `sandbox` / `tracer` / `evaluator` / `state` / `bus` / `metrics` / `async_delegates`。

## 关键横切机制

| 机制 | 所在 | 一句话 |
|---|---|---|
| 预算树 | guard.rs | `Budget{remaining_steps, deadline, cancels:Vec}` 克隆传播，任一取消标记置位即在步骤边界停 |
| 检查点 | state.rs | 每次状态迁移 `save(state)`；file 后端消息级增量追加 |
| 事件总线 | engine/events.rs | 15 种事件同步分发给订阅者（前端/指标/持久化） |
| 失败语义 | registry/mod.rs `missing()` | required/fail → 装配错误；否则降级内置 + WARNING |
| 熔断 | circuit.rs | 17 个非 LLM 远端调用点统一 `guarded()` + `slot_breaker(8, 0.75, 5s)`（失败率 ≥75% 打开 5s 快速失败）；LLM 另有 fallback_to 降级链 |
| 运行注册表 | run_loop.rs `RunRegistry` | 全部活跃运行可列举/按 run_id 寻址；挂起保留，终态摘除（`agent.list_runs`） |
| draining | supervisor.rs | SIGTERM → 拒新任务 → 等在途运行 + 异步 delegate（≤30s grace） |

## 图与规格的可复现性

- [diagrams/system-architecture.architecture.json](diagrams/system-architecture.architecture.json) / [eval-dataflow.dataflow.json](diagrams/eval-dataflow.dataflow.json)：archify 规格，`archify render` 可再生；交付的 HTML 9/9 项 artifact 检查通过。
- [diagrams/run-loop-state-machine.svg](diagrams/run-loop-state-machine.svg)：仓库手绘风格（同 [architecture/diagrams/gen.py](../architecture/diagrams/gen.py) 调色板）。
- 交互版 HTML 保留在同目录（可缩放/检索/关系追踪）。
