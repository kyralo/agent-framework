# 评测体系设计

> 代码：`defaults/evals.rs`（语义源）、`run_loop.rs`（运行门）、`eval_cli.rs`、三语言 SDK `evaluate`。
> 数据流图：[eval-dataflow](../diagrams/eval-dataflow.svg)（交互版 [HTML](../diagrams/eval-dataflow.html)）。

![评测体系数据流](../diagrams/eval-dataflow.svg)

## 判分语义（内核定义一次）

`defaults/evals.rs::check` 是唯一语义源，SDK 手工移植 + parity 测试锁定：

- **规则前缀**：`exact:`（完全相等）/ `starts:` / `ends:` / `contains:`（缺省）。
- **空白语义**：只 trim **实际输出**，期望值按字面比较——`exact:␣abc␣`（␣=空格）不匹配 `abc`；缺省 contains 基于 trim 后的输出。
- **未知前缀按字面 contains**（兼容旧清单），`how` 字段报实际匹配的前缀名、无前缀报 `"contains"`——三语言一致，测试锚定。
- **judge 前缀**：`judge:<评判标准>` → LLM-as-judge，严格口径：回答不以 PASS 开头即 FAIL。judge 异常 → 只挂当次运行，批次继续（三语言一致）。
- **profile 透传**：任务未声明（或空串——三语言一致的约定）→ 调用方默认/default；评测必须跑在目标 agent 上。

## 三层入口

| 层 | 入口 | 判分 | 输出 |
|---|---|---|---|
| **运行门** | manifest `profile.eval {expect, require_pass}` | 运行内自动（judge 用该 profile 的模型） | `EvalCompleted` 事件；`require_pass=true` 未过 → run 失败 |
| **eval CLI** | `agent-kit eval --task-set tasks.json [--k 5]` | 装配语义与 run 一致；judge 经 `--judge-profile` 路由到指定 profile 的模型（缺省全局主模型） | Pass@k / Pass^k / 平均步数 / 总 tokens，`--json` |
| **SDK evaluate** | `AgentKit.evaluate(tasks, k, judge?, profile?)` | 入口进程内，judge 回调注入 | `{"summary": {...}, "tasks": [...]}` JsonNode/Dict |

三层不互相依赖：运行门是流水线回归门；CLI 评的是装配后的基座；SDK 评的是任意 `run` 实现（插件型 Agent 无需外部评测进程）。

## 口径

- **Pass@k** = k 次中任一通过的任务占比（any）。
- **Pass^k** = k 次全部通过的任务占比（all）。
- `k < 1` 三语言一致拒绝（ValueError / IllegalArgumentException / Error）。

## 已知差异与限制

- CLI judge 缺省用全局主模型；`--judge-profile <名>` 可路由到指定 profile 的模型（与运行门对齐）。
- echo 内置模型下开放式任务（judge）无法通过，属预期。
- 自评偏差：judge 复用被评模型。
