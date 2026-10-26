# ops-agent-ts · IT 运维工单 Agent（TypeScript SDK 场景演示）

与 Java 版 [ops-agent-demo](../ops-agent-demo/)、Python 版
[ops-agent-py](../ops-agent-py/) **完全同构**的 TypeScript 版本:
一个 LlmProvider 用确定性逻辑扮演"模型决策",演示引擎四种能力的组合使用。

## 场景与链路(三语言一致)

| 任务 | 路由 | 演示的引擎能力 |
|---|---|---|
| 引导:灌入运维手册 | `retrieval_add`(内置) | RAG 知识库写入、自动分块 |
| "JVM 怎么调优?" | `retrieval_search` | RAG 检索(CJK 2-gram) |
| "当前有什么告警?" | `query_alerts`(只读,直接执行) | 业务工具注册、SideEffect.READ |
| "重启应用服务" | `run_command`(DANGEROUS) | 审批挂起 → 批准/拒绝 → 幂等键执行 |

## 运行

### 方式一:bun 直接跑 TS(无需编译)

```bash
# 前置:构建引擎一次
cd ../agent-kit/core && cargo build --release

AGENT_KIT_BASE=../agent-kit/core/target/release/agent-kit \
AGENT_KIT_RAG=on AGENT_KIT_MEMORY=on \
bun run src/ops-app.ts
```

### 方式二:tsc 编译后 node 运行

```bash
npm install          # 仅 devDependencies:typescript + @types/node
npm run build        # tsc 严格模式类型检查;SDK 源码经相对导入一并编译
AGENT_KIT_BASE=../agent-kit/core/target/release/agent-kit \
AGENT_KIT_RAG=on \
node dist/ops-agent-ts/src/ops-app.js
```

注意 `tsconfig.json` 的 `rootDir` 设为工程上级目录:`../agent-kit/sdk-typescript/src`
被一并编进 `dist/`,输出与源码的相对结构镜像一致。

变量与开关:同 Python 版(`--task` / `--deny`;`AGENT_KIT_RAG=on` 开启 RAG)。

## 预期输出(摘要)

```
=== 引导: 灌入运维知识库 ===
[结果] [结论] added 2 chunk(s) from source 'ops-manual'
=== 任务: JVM 怎么调优? ===
[结果] [结论] [1] (score=0.092, source=ops-manual)      ← RAG 命中
=== 任务: 当前有什么告警? ===
[结果] [结论] alerts(scope=all): [P2] api-gateway-1 CPU 87% ... total=2 active
=== 任务: 重启应用服务 ===
[审批] 挂起: role(s) ["operator"] require approval for 'run_command' (rule "dangerous")
[审批] 批准
[结果] [结论] executed 'systemctl restart app' (idempotency=r-…-10:cmd1)
```

## 代码结构

```
src/ops-app.ts    # 主入口:构建插件+基座,引导灌库,跑任务,审批恢复循环
src/ops-llm.ts    # LlmProvider:路由"模型决策"(真实产品中由提示词+真实模型承担)
src/ops-tools.ts  # QueryAlertsTool(READ) / RunCommandTool(DANGEROUS → 引擎审批)
manifest.toml     # RBAC 角色表 / profiles / layers(rbac + sqlite)
```

## 语言差异提醒(踩过的坑)

TS SDK 的 `RunResult` 用 **getter 属性**(`r.answer` / `r.steps` / `r.resumeToken`),
不是方法——从 Java 版移植时容易写成 `r.answer()`;`suspended()` / `finished()` 才是方法。
另外 `ToolCall` / `CallContext` 类型从 `model.ts` 导入(`spi.ts` 未 re-export,tsc 会报 TS2459)。

## 接真实模型

把 `OpsLlm.complete` 换成真实 HTTP 调用即可;收到的是含工具清单的 `LlmRequest`,
返回带 `tool_calls` 的 `LlmResponse`,其余机制全部不变。
