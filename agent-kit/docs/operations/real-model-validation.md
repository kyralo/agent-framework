# 真实模型验证（P0-1）

> 目的：用真实 Provider（OpenAI / Anthropic / Gemini）跑非 demo 任务，验证 12 槽位抽象在真实模型行为下是否成立。
> 这不是单测：需要 API key，默认不进 CI；结果按本页模板记录到 `docs/operations/` 或发布说明。
>
> 当前状态（2026-11-27）：已用本地 mock 跑通 HTTP/SSE/function-calling 管线；三家真实 Provider
> 因当前环境无 API key 尚未执行，下方 gap log 仍待真实结果填充。

## 为什么需要这一步

仓库里的 demo（`ops-agent-*`、`demo_llm.py`）都用确定性模型，验证的是引擎机制，不是模型行为。真实模型会暴露确定性模型没有的问题：

- 工具调用与流式增量的交错顺序
- provider 特有的推理 token / prompt caching / 结构化输出
- 多轮工具调用后的“基于观察作答”纪律
- 审批挂起/恢复期间模型上下文的连续性
- 长上下文 / 增量历史缓存的命中率

这些问题的结论比“再补一个适配器”更重要：如果 12 槽位抽象在真实模型下频繁泄漏，需要先修抽象，而不是继续加功能。

## 前置条件

```bash
cd agent-kit/core && cargo build --release
export AGENT_KIT_BASE=$PWD/target/release/agent-kit
```

三选一：

```bash
export OPENAI_API_KEY=...
export ANTHROPIC_API_KEY=...
export GEMINI_API_KEY=...          # 或 GOOGLE_API_KEY
```

> 安全：API key 只放进程环境，不写入 manifest、不提交仓库；CI 只在受保护的 nightly secret job 中使用。
> 审批：`ops` 场景会把危险命令交给引擎审批并自动批准；这是演示语义，生产环境应接人工审批前端。

## 场景一：IT 运维（ops）

真实模型 + 真实业务工具（RAG 检索 / 只读告警 / 危险命令审批）：

```bash
cd agent-kit
export AGENT_KIT_RAG=on

# OpenAI
python3 scripts/provider_smoke.py --provider openai --model gpt-4o-mini --scenario ops --strict

# Anthropic
python3 scripts/provider_smoke.py --provider anthropic --scenario ops --strict

# Gemini
python3 scripts/provider_smoke.py --provider gemini --scenario ops --strict
```

脚本会：

1. 启动基座 + `ops-agent-py` 插件（真实适配器 + 运维工具）
2. 把 JVM 运维手册经 `retrieval_add` 灌入知识库
3. 依次跑“JVM 怎么调优 / 当前有什么告警 / 重启应用服务”
4. 自动批准危险命令的挂起，记录 steps / tools / approvals / 耗时
5. `--strict` 下断言每类任务确实调用了预期工具（`retrieval_search` / `query_alerts` / `run_command`）

单独跑某个任务：

```bash
python3 scripts/provider_smoke.py --provider openai --scenario ops \
  --tasks "当前有什么告警?" --strict
```

## 场景二：Coding（coding）

临时 Python 项目：模型读文件、改 bug、跑测试，验证内置 `file_*` 与 `run_command` 在真实模型下的可用性：

```bash
python3 scripts/provider_smoke.py --provider openai --model gpt-4o-mini --scenario coding --strict
```

脚本会：

1. 在临时目录创建 `calc.py`（含 bug）与 `test_calc.py`
2. 写一份临时 manifest：`llm` 插件 + 内置文件工具 + `sandbox.builtin = "local"`（workdir 指向临时目录）
3. 让模型修复 `calc.py`，只允许改这个文件
4. 运行结束后在宿主机上直接跑 `python3 test_calc.py`；返回码 0 才算通过

> `local` 沙箱只做超时/输出上限，**不是安全隔离**。不要把这个场景指向不可信代码或生产目录。

两个场景一起跑：

```bash
python3 scripts/provider_smoke.py --provider openai --model gpt-4o-mini --scenario all --strict --out /tmp/real-model-report.json
```

## 不接真实模型也能验证管线（mock）

本地 mock 走真实 HTTP + SSE + function calling 协议，用来验证适配器/管线/工具路由，不验证模型能力：

```bash
python3 scripts/mock_llm.py 18080 &
python3 scripts/provider_smoke.py --provider openai \
  --base-url http://127.0.0.1:18080/v1 --model mock-1 --scenario ops --strict
```

CI 可以跑这一条作为“管线未退化”的门禁；真实 Provider 结果单独记录。

## 用任务集做 Pass@k / Pass^k

`examples/eval/real-tasks.json` 是 12 条运维任务（RAG / 告警 / 审批 / 决策），`expect` 使用 `judge:` 标准。用 Python SDK 的 `evaluate()` 跑，judge 建议用**不同厂商**的模型，降低自评偏差：

> 两个前提（否则任务集跑不出有效结果）：
> 1. `AgentKit.evaluate()` 内部只调用 `run()`，**不会自动 resume**。`approval-restart` / `approval-cleanup`
>    会触发 `run_command` 审批挂起，直接跑会得到 `status == "suspended"`、`answer` 为空，judge 必然判错。
>    下面用 `AutoApproveKit` 在每次 `run()` 后把审批自动走完。
> 2. RAG 必须在 `start()` 前设置 `AGENT_KIT_RAG=on`，并先执行一次 `写入知识库: <JVM_MANUAL>`；
>    否则 6 条 `rag-*` 任务没有知识库可查。

```python
import json
import os
import sys
sys.path.insert(0, "../ops-agent-py")   # 复用运维场景工具；路径按你的目录调整

from agentkit import AgentKit, PluginRuntime, OpenAIAdapter, AnthropicAdapter
from agentkit.models import LlmRequest, Message
from ops_app import JVM_MANUAL
from ops_tools import QueryAlertsTool, RunCommandTool

os.environ["AGENT_KIT_RAG"] = "on"      # 必须在 AgentKit.start() 之前设置

tasks = json.load(open("examples/eval/real-tasks.json"))["tasks"]
llm = OpenAIAdapter(model="gpt-4o-mini")             # 被评模型
judge = AnthropicAdapter(model="claude-sonnet-4-5")  # 评审模型（不同厂商）

def judge_yes_no(criteria: str, answer: str) -> bool:
    resp = judge.complete(None, LlmRequest(
        messages=[
            Message.system("You are a strict judge. Reply with YES or NO only."),
            Message.user("Criteria: %s\n\nAnswer: %s" % (criteria, answer)),
        ],
        tools=[],
    ))
    return (resp.message.content or "").strip().lower().startswith("yes")


class AutoApproveKit(AgentKit):
    """evaluate() 不会 resume；评测时自动批准危险命令，避免 suspended 被当成空答案。"""

    def run(self, *args, **kwargs):
        r = super().run(*args, **kwargs)
        for _ in range(10):
            if not r.suspended():
                break
            r = self.resume(r.resume_token, True)
        return r


plugin = PluginRuntime("ops-agent-py", llm=llm,
                       tools=[QueryAlertsTool(), RunCommandTool()], version="0.1.0")
with AutoApproveKit(manifest="../ops-agent-py/manifest.toml", plugin=plugin).start() as kit:
    # 先灌知识库，否则 rag-* 任务无内容可检索。
    kit.run("写入知识库: " + JVM_MANUAL, profile="live")
    report = kit.evaluate(tasks, k=3, profile="live", judge=judge_yes_no)
```

`judge_yes_no` 把评审模型包装成 `(criteria, answer) -> bool`；实现可参考 [评测设计](../engineering/design/eval-system.md)。
`profile="live"` 使用 `ops-agent-py/manifest.toml` 里的真实模型提示词；`k=3` 同时给出 Pass@k（能力上限）与 Pass^k（连续可靠性）。
若不想自动批准审批任务，也可以从任务集中剔除 `approval-*` 后再调 `evaluate()`；不要把 `suspended` 直接当作失败样本。

## 结果记录模板

每次验证在发布说明或本目录新增一节，至少包含：

| 字段 | 示例 |
|---|---|
| 日期 / commit | 2026-11-26 / `8407de4` |
| Provider / 模型 | OpenAI `gpt-4o-mini` |
| 场景 | ops / coding / eval（k=3） |
| 通过项 | ops 3/3，coding 1/1，eval Pass@3=0.92 / Pass^3=0.67 |
| 成本 | 总 tokens / 估算美元 |
| 失败与归因 | 任务名 + 首个偏离步骤 + 是否抽象泄漏 |
| 结论 | 是否阻塞发布；需要修抽象还是修提示词 |

## 抽象边界 gap log

真实模型暴露的问题按四类记录，直接对应“要不要改内核”：

1. **Provider 特性缺失**：推理 token、prompt caching、结构化输出、多模态——是否需要新槽位/能力协商？
2. **工具协议差异**：并行工具调用、工具结果顺序、空参数、错误形状——适配器能否吸收？
3. **上下文行为**：增量历史缓存 miss、长上下文截断、system 注入位置——内核策略是否足够？
4. **审批/恢复**：挂起期间模型上下文是否连续、恢复后是否重复调用工具——检查点语义是否成立？

每条 gap 标注：影响范围、临时绕过、是否需要内核改动、对应 issue/commit。

## 验收标准（P0-1）

- 三家 Provider 至少各跑通 1 次 `ops --strict`（本机有 key 时）
- `coding --strict` 至少 1 家通过（模型能读文件、改文件、跑测试）
- `examples/eval/real-tasks.json` 至少 1 家跑完 k=3，记录 Pass@k / Pass^k 与成本
- gap log 有结论：哪些是适配器问题、哪些是提示词问题、哪些需要内核演进
- 没有 key 的环境：mock 管线测试通过，且本文档的复现命令可直接执行

## 相关

- [接入文档](../getting-started/integration.md)
- [安全与 RBAC](../guides/security-rbac.md)
- [已知限制](../process/known-limitations.md)
- [基准参考](../reference/benchmarks.md)
- [部署与排障](runbook.md)
