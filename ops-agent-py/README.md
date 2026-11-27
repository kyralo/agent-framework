# ops-agent-py · IT 运维工单 Agent（Python SDK 场景演示）

与 Java 版 [ops-agent-demo](../ops-agent-demo/) **完全同构**的 Python 版本:
一个 LlmProvider 用确定性逻辑扮演"模型决策",演示引擎四种能力的组合使用。

## 场景与链路(三语言一致)

| 任务 | 路由 | 演示的引擎能力 |
|---|---|---|
| 引导:灌入运维手册 | `retrieval_add`(内置) | RAG 知识库写入、自动分块 |
| "JVM 怎么调优?" | `retrieval_search` | RAG 检索(CJK 2-gram) |
| "当前有什么告警?" | `query_alerts`(只读,直接执行) | 业务工具注册、SideEffect.READ |
| "重启应用服务" | `run_command`(DANGEROUS) | 审批挂起 → 批准/拒绝 → 幂等键执行 |

## 运行

```bash
# 前置:构建引擎一次
cd ../agent-kit/core && cargo build --release

AGENT_KIT_BASE=../agent-kit/core/target/release/agent-kit \
AGENT_KIT_RAG=on AGENT_KIT_MEMORY=on \
python3 ops_app.py
```

变量与开关:

- `AGENT_KIT_BASE`(必填):引擎二进制;SDK 依次找 `base=` 参数 → 环境变量 → pip 安装时内嵌的二进制。
- `AGENT_KIT_RAG=on`:开启内置 RAG;关闭时引导步骤自动跳过。
- `--task "..."` 只跑单个任务;`--deny` 审批弹起后拒绝(演示拒绝路径)。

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
ops_app.py     # 主入口:构建插件+基座,引导灌库,跑任务,审批恢复循环
ops_llm.py     # LlmProvider:路由"模型决策"(真实产品中由提示词+真实模型承担)
ops_tools.py   # QueryAlertsTool(READ) / RunCommandTool(DANGEROUS → 引擎审批)
manifest.toml  # RBAC 角色表 / profiles / layers(rbac + sqlite)
```

## 接真实模型

确定性 `OpsLlm` 只用于演示引擎机制。真实模型用 `--live`：

```bash
# OpenAI
OPENAI_API_KEY=... python3 ops_app.py --live --provider openai --model gpt-4o-mini

# Anthropic / Gemini
ANTHROPIC_API_KEY=... python3 ops_app.py --live --provider anthropic
GEMINI_API_KEY=... python3 ops_app.py --live --provider gemini

# 本地 OpenAI 兼容服务 / mock
python3 ops_app.py --live --provider openai \
  --base-url http://127.0.0.1:18080/v1 --model mock-1
```

`--live` 使用 `manifest.toml` 里的 `profiles.live`（系统提示词约束工具路由与作答纪律），
引擎的 RBAC/审批/预算/事件机制不变。真实模型是否按预期调用 `retrieval_search` /
`query_alerts` / `run_command`，用 [`provider_smoke.py`](../agent-kit/scripts/provider_smoke.py)
的 `--strict` 断言；完整验证流程见
[真实模型验证](../agent-kit/docs/operations/real-model-validation.md)。
