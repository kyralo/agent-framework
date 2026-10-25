# ops-agent-demo · IT 运维工单 Agent（Java SDK 场景演示）

基于 Agent Kit Java SDK 的场景级演示：一个 LlmProvider 用确定性逻辑扮演"模型决策"，
演示引擎四种能力的**组合使用**（不是并列开关，同一场景里互相配合）。

同构实现：[Python 版 ops-agent-py](../ops-agent-py/) · [TypeScript 版 ops-agent-ts](../ops-agent-ts/)，
三语言场景、manifest、路由决策与预期输出完全一致，可对照阅读验证 SDK API 的对等性。

## 场景与链路

| 任务 | 路由 | 演示的引擎能力 |
|---|---|---|
| 引导：灌入运维手册 | `retrieval_add`（内置） | RAG 知识库写入、自动分块 |
| "JVM 怎么调优?" | `retrieval_search` | RAG 检索（CJK 2-gram，无词典标准） |
| "当前有什么告警?" | `query_alerts`（只读，直接执行） | 业务工具注册、SideEffect.READ |
| "重启应用服务" | `run_command`（DANGEROUS） | 审批挂起 → 人工批准/拒绝 → 幂等键执行 |
| 全程 | operator 角色 | RBAC：allow read/write，ask dangerous |

架构分工：**插件带策略（LLM、工具），基座管机制**（任务循环、权限、审批、检查点、RAG、事件流）。
基座是应用拉起的子进程——应用退出它自动退出，部署只需管一个进程。

## 运行

前置：构建引擎与 SDK（各一次）

```bash
cd ../agent-kit/core && cargo build
cd ../agent-kit/sdk-java && mvn -q package -DskipTests
```

运行演示（在 `ops-agent-demo/` 下）：

```bash
mvn -q compile
JACKSON=$(find ~/soft/maven/repository/com/fasterxml/jackson/core -name '*.jar' | tr '\n' ':')
AGENT_KIT_BASE=../agent-kit/core/target/debug/agent-kit \
AGENT_KIT_RAG=on AGENT_KIT_MEMORY=on \
java -cp "target/classes:../agent-kit/sdk-java/target/agent-kit-sdk-0.1.0.jar:$JACKSON" \
  com.example.opsagent.OpsApp
```

变量与开关：

- `AGENT_KIT_BASE`（必填）：agent-kit 引擎二进制路径。
- `AGENT_KIT_RAG=on`：开启引擎内置 RAG（知识库灌入 + 检索）。关闭时引导步骤自动跳过。
- `AGENT_KIT_MEMORY=on`：开启记忆工具。
- `--task "..."`：只跑单个任务；`--deny`：审批弹起后选择**拒绝**（演示拒绝路径）。

## 预期输出（摘要）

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
[结果] [结论] executed 'systemctl restart app' (idempotency=r-…-10:cmd1)  ← 幂等键
```

## 代码结构

```
src/main/java/com/example/opsagent/
├── OpsApp.java          # 主入口:构建插件+基座,引导灌库,跑任务,审批恢复循环
├── OpsLlm.java          # LlmProvider:路由"模型决策"(真实产品中由提示词+真实模型承担)
├── QueryAlertsTool.java # 只读业务工具(SideEffect.READ)
├── RunCommandTool.java  # 危险操作工具(SideEffect.DANGEROUS → 引擎审批)
└── Json.java            # 极简 JSON 构建辅助
manifest.json            # RBAC 角色表 / profiles / layers(rbac + sqlite)
pom.xml                  # systemPath 引用 ../agent-kit/sdk-java/target/agent-kit-sdk-0.1.0.jar
```

## 接真实模型

把 `OpsLlm` 的确定性路由替换为真实 HTTP 调用即可——SDK 的 `LlmProvider.complete()`
收到的是含工具清单的 `LlmRequest`，返回带 `tool_calls` 的 `LlmResponse`，其余机制全部不变。
