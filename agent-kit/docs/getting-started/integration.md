# Agent Kit 接入文档

> 面向要把 Agent Kit 用进自己项目的开发者。代码是唯一事实来源——本文所有接口、参数、环境变量均来自当前实现。
>
> 快速上手见 [QUICKSTART.md](quickstart.md)；协议规范见 [docs/protocol.md](../reference/protocol.md)；接口汇总见 [docs/interfaces.md](../reference/interfaces.md)。

---

## 1. 架构一览

```
你的应用（Java / Python / TypeScript）
    │  AgentKit.start() 拉起基座子进程
    ▼
Rust 基座（agent-kit serve）
    │  引擎：循环 / RBAC / 评审门 / 待办板 / 压缩 / 溢盘 / 断路器
    │  内置工具：file_read/edit/write · todo_write · team_note · read_reference
    │            retrieval_* · memory_* · clock · delegate · skill_load
    ▼
你的扩展（LLM 适配器 + 工具）——经消息管线接入
```

你只需要做三件事：**选模型、写工具、配清单**。其余（循环、审批、预算、检查点、事件流）由引擎承担。

## 2. 四条接入路径

### 2.1 路径一：接入模型（必选，llm 槽位）

三语言 SDK 均内置 OpenAI 兼容适配器，支持 OpenAI / Azure / Ollama / vLLM 端点。

**Python（零外部依赖）**

```python
from agentkit import AgentKit, PluginRuntime, OpenAIAdapter

llm = OpenAIAdapter(
    base_url="http://localhost:11434/v1",   # Ollama；OpenAI 用 https://api.openai.com/v1
    api_key="ollama",                        # 缺省读 OPENAI_API_KEY 环境变量
    model="llama3",
    max_retries=3,                           # 指数退避重试
)
plugin = PluginRuntime("my-app", llm=llm, tools=[...])
```

**Java（java.net.http，无额外依赖）**

```java
LlmProvider llm = new OpenAIAdapter("http://localhost:11434/v1", null, "llama3");
PluginRuntime plugin = PluginRuntime.builder("my-app").llm(llm).build();
```

**TypeScript（原生 fetch，Node 18+）**

```typescript
const llm = new OpenAIAdapter({ baseUrl: "http://localhost:11434/v1", model: "llama3" });
const plugin = new PluginRuntime({ name: "my-app", llm, tools: [...] });
```

自定义模型（如 Anthropic 原生 Messages API）：实现 `LlmProvider` 接口的 `name()` / `complete()`，可选重写 `streaming()` / `complete_stream()`（返回真则走流式增量）。

### 2.2 路径二：注册工具（tools 槽位，多实现并存）

```python
from agentkit.models import ToolSpec, ToolResult
from agentkit.spi import Tool

class SearchDocs(Tool):
    def spec(self):
        return ToolSpec(
            name="search_docs",
            description="Search internal documentation. Use when the user asks about company policies or product specs.",
            parameters={"type": "object",
                        "properties": {"query": {"type": "string"}},
                        "required": ["query"]},
            side_effect="read",      # read=直接执行 / write=需审批 / dangerous
            timeout_ms=5000,         # 引擎强制超时
        )

    def invoke(self, ctx, args):
        # ctx.run_id / ctx.idempotency_key（副作用去重）/ ctx.cancelled()（提前退出）/ ctx.roles（RBAC）
        return ToolResult.ok(f"results for {args['query']}")
```

工具治理由引擎承担，你不需要处理：超时强制断开、只读工具自动并行、写工具审批挂起、RBAC 裁决与隐藏、大结果溢盘（>64KB 自动转引用）、幂等键防重复执行。

接入 MCP 生态：基座内置 MCP stdio 客户端，`register_mcp_tools(&mut registry, "npx", &["-y", "@modelcontextprotocol/server-filesystem", "/data"])` 一行接入任意 MCP server 的全部工具。

### 2.3 路径三：配置清单（manifest.toml）

```toml
manifest_version = 1
protocol_version = 1

[limits]
total_steps = 32
max_depth = 3
parallel_tools = 4
llm_timeout_ms = 120000
context_budget = 24000
result_ref_bytes = 65536

[roles.viewer]
allow = ["read"]
deny = ["write", "dangerous"]

[roles.operator]
allow = ["read", "write"]
ask = ["dangerous"]

[roles.admin]
allow = ["*"]

[profiles.default]
max_steps = 8

[profiles.writer]
system_prompt = "You are a spec writer."

[profiles.writer.review]
critic = "critic"
max_revisions = 2

[profiles.critic]
system_prompt = "You are a strict reviewer."
max_steps = 3
roles = ["viewer"]

[[layers.capability.llm.extensions]]
plugin = "my-app"
mode = "replace"
required = true

[[layers.capability.tools.extensions]]
plugin = "my-app"
mode = "add"
required = true

[layers.foundation.state_store]
builtin = "sqlite"
```

启动并运行：

```python
with AgentKit(manifest="manifest.toml", plugin=plugin,
              base="core/target/release/agent-kit").start() as kit:
    r = kit.run("起草一份部署规范", profile="writer", roles=["operator"])
    while r.suspended():                          # 写工具等审批
        print(r.suspended_reason)
        r = kit.resume(r.resume_token, approve=True)
    print(r.answer)
```

### 2.4 路径四：纯 Rust 嵌入（无 SDK）

```bash
agent-kit run "your prompt" --manifest manifest.toml --expect "关键词"
```

`Runtime::build(&manifest, None, frontend)` 直接装配，适合嵌入既有 Rust 服务。

## 3. 内置能力（开箱即用，无需注册）

| 能力 | 工具/机制 | 触发方式 |
|---|---|---|
| 规划 | `todo_write` + 待办板 | 模型自我规划；Planner 分解自动种子化；计划每步注入上下文、随检查点保存 |
| 反思 | 评审门 | profile 配 `review`；答案先经 critic 子运行审查，不通过带反馈修订，次数硬顶 |
| 多智能体 | `delegate` + `team_note_write/read` | 模型调 delegate 起子运行（独立上下文/预算继承/可并行）；团队笔记会话级共享 |
| 文件操作 | `file_read/file_edit/file_write` | 自动注册；路径限定 `AGENT_KIT_WORKDIR`，`file_edit` 唯一匹配否则报错并给候选 |
| RAG 检索 | `retrieval_add/search` | `AGENT_KIT_RAG=on` 启用；TF-IDF+余弦，SQLite 持久化 |
| 用户记忆 | `memory_write/read` | `AGENT_KIT_MEMORY=on`；四格式（simple/enhanced/json_card/advanced 含实体消歧） |
| Skills | `skill_load` + 目录常驻 | `AGENT_KIT_SKILLS_DIR=skills`；SKILL.md frontmatter 常驻，正文按需加载 |
| 大结果 | 溢盘 + `read_reference` | 超过 `result_ref_bytes` 自动落盘转引用 |
| 上下文压缩 | 分层管线（`layered`）| 超 `context_budget` 依次：噪声直接删除 → 截断旧工具结果 → 上下文感知 LLM 摘要（带查询意图 + `[COMPRESSED]` 防重复 + 连续失败熔断）→ 滚动窗口；丢弃段溢盘进 notes（`ContextAssembler` 槽位经清单选内置实现；管线扩展在路线图） |
| 状态栏 | `LlmRequest.status_bar` | 每步自动注入（步数/预算/工具计数/时间），独立字段不破坏增量与缓存 |

## 4. 可选 SPI（契约已定义，按需实现）

| 接口 | 槽位/模式 | 管线 | 说明 |
|---|---|---|---|
| `LlmProvider` | llm / replace | ✅ | 模型层（必选其一：适配器或自实现） |
| `Tool` | tools / add | ✅ | 工具（多实现并存） |
| `PermissionPolicy` | permission / replace | ✅ | 权限（默认 read_only；清单选 rbac 启用角色表）；fail-closed |
| `Hook` | hooks / intercept | ✅ | 工具调用前后拦截（审计/格式化/阻断）；fail-open |
| `ContextAssembler` | context / replace | ✅ | 上下文组装策略（默认 budget；fail-open 回退内置组装器） |
| `Planner` | planner / replace | ✅ | 任务分解（默认 noop；>1 步自动种子化待办板；错误透传） |
| `Tracer` / `Evaluator` / `Sandbox` / `MemoryStore` / `StateStore` | 各槽位 | ✅ | 追踪（fail-open）/ 评测（fail-closed）/ 沙箱（经 `run_command`）/ 记忆 / 检查点（不透明 JSON） |

### 入口侧评测（SDK evaluate）

三语言 SDK 提供 `evaluate(tasks, k, judge)`：入口进程内跑批（复用 `run`），规则前缀
`contains/exact:/starts:/ends:` 本地判分（`how` 报实际匹配的前缀名，无前缀报 `contains`，
三语言一致）。判分与内核 evaluator 同语义：**只忽略实际输出的首尾空白，期望值按字面比较**
（`exact:␣abc␣`——`␣` 表示空格——不匹配 `abc`，因为期望值按字面比较；缺省 contains 也基于 trim 后的输出）。`judge:<标准>` 走 judge
回调——把 SDK 的 llm 适配器包成 `(criteria, answer) -> bool` 传入即可。任务 `profile` 为空串
视同未设置（三语言一致的约定），回退调用方默认/default。返回 `summary`（Pass@k/Pass^k）
与逐任务明细；不依赖内核 CLI，插件型 Agent 无需外部评测进程。

管线已接通**全部 11 个槽位**。`required: true` 对所有槽位生效：声明扩展的插件未接入时装配失败，而不是静默降级到内置。

## 5. 配置参考

### 环境变量（基座行为）

| 变量 | 作用 | 默认 |
|---|---|---|
| `AGENT_KIT_TOKEN` | 启动口令（所有连接握手必带） | 无 |
| `AGENT_KIT_BASE` | 基座二进制路径（SDK 拉起用） | pip 安装时自动发现 |
| `AGENT_KIT_STATE_DIR` | sqlite/file/memory/RAG 的存储根目录 | `./.agent-kit-state` |
| `AGENT_KIT_WORKDIR` | 文件三件套的工作区根（拒绝越界） | 当前目录 |
| `AGENT_KIT_RAG` | `on` 注册检索工具 | off |
| `AGENT_KIT_MEMORY` | `on` 注册记忆工具 | off |
| `AGENT_KIT_SKILLS_DIR` | Skills 扫描目录 | 不启用 |
| `AGENT_KIT_METRICS_PORT` | Prometheus /metrics 端口 | 不启用 |
| `AGENT_KIT_LOG_FORMAT` | `json` 结构化日志 | 文本 |
| `AGENT_KIT_SANDBOX_TIMEOUT_MS` | local 沙箱执行超时 | 10000 |
| `AGENT_KIT_CONTEXT_BUDGET` | 上下文字符预算（清单 `limits.context_budget` 优先生效） | 24000 |

### CLI

```bash
agent-kit validate --manifest m.json        # 清单校验
agent-kit serve  --manifest m.json --listen 0.0.0.0:7878 [--exit-on-stdin-eof]
agent-kit run    "prompt" --manifest m.json --expect "子串"
agent-kit eval   --task-set tasks.json --k 5 --manifest manifest.eval.json   # Pass@k / Pass^k
agent-kit attribute --run <run_id> --manifest m.json            # 失败归因（首个偏离步骤）
agent-kit inspect [--session <id>] [--run <id>]
```

eval 的装配语义与 `run` 完全一致：清单声明了扩展才起管线等待接入；required 插件缺失 → 装配失败；
optional 缺失 → 降级内置并打覆盖面 WARNING——此时评的是内置降级，结果不代表你配置的模型/工具（评测插件 Agent 请让插件先接入，或走入口侧 SDK 评测）。旗标：`--approve` 自动批准写类审批（跑批必备，否则非 TTY 下一律拒绝）、`--state-dir <dir>` 隔离状态目录（勿写入生产库）、`--json` 单条 JSON 汇总到 stdout（进度在 stderr，CI 可解析）。

任务集格式（eval，`{"tasks":[...]}` 或顶层裸数组均可；`name`/`profile` 可选）：

```json
{ "tasks": [
    { "name": "时钟", "input": "what time is it", "expect": "starts:tool result: unix_time=" },
    { "name": "精确", "input": "hello", "expect": "exact:echo: hello", "profile": "worker" },
    { "name": "开放", "input": "写一首诗", "expect": "judge:必须是五言绝句格式" }
] }
```

`expect` 前缀：`contains:`（缺省）/ `exact:` / `starts:` / `ends:` 走内置规则判分；`judge:<评判标准>` 走 LLM-as-judge——经当前模型层判 PASS/FAIL（严格口径：回答不以 PASS 开头即 FAIL），echo 内置模型下开放式任务无法通过，属预期。汇总输出 Pass@k（k 次中任一通过）/ Pass^k（k 次全部通过）/ 平均步数 / 总 tokens。

### Docker

```bash
docker compose up -d                          # 基座 + PostgreSQL
docker compose --profile monitoring up -d     # + Prometheus + Grafana
```

## 6. 健康检查与关停

```python
kit.status()   # {"status":"ready|draining","in_flight":0,"events_total":42,"uptime_secs":300,"version":"0.1.0"}
```

- **优雅关停**：SIGTERM/SIGINT → 拒绝新任务（`draining`）→ 等在途运行完成（30s 宽限）→ 退出；K8s readiness 探 `status` 即可平滑摘流。
- **强杀安全**：入口进程被 kill -9 时基座经 stdin 管道关闭自动退出，不留孤儿。

## 7. 事件流（可观测）

统一事件（随 run 响应返回 + 控制连接实时推送 `event` 帧，共 15 种）：`run_started`、`llm_delta`、`llm_responded`、`llm_usage`、`context_compressed`、`todo_updated`、`review_looped`、`eval_completed`、`delegate_started`、`tool_started`、`tool_finished`、`run_suspended`、`run_resumed`、`run_finished`、`run_failed`（15 种）。

Prometheus 指标（`AGENT_KIT_METRICS_PORT`）：`agent_kit_runs_total/failed/suspended`、`llm_calls/tokens_total`、`tool_calls/errors_total`、`events_published_total`、`connections_active`、`in_flight`。

## 8. 常见问题

| 问题 | 处理 |
|---|---|
| 启动报 "Rust base binary not found" | 传 `base=` 或设 `AGENT_KIT_BASE`，或 `pip install` wheel（自动发现内嵌二进制） |
| 工具总被拒绝 | 检查 RBAC：清单 `roles` + profile/run 的 `roles`；被 Deny 的工具对模型不可见 |
| 运行总是挂起 | 写副作用工具默认 `ask`——入口需 `resume(token, approve)`，或清单给该角色 `allow` |
| 上下文越来越贵 | 确认 `context_budget`/`result_ref_bytes` 生效；工具返回大文本会自动溢盘转引用 |
| 增量历史何时全量重发 | 前缀被压缩改写、并行子运行交错、或插件回 `history_miss`——引擎自动全量重发一次 |
| 如何看失败原因 | `agent-kit attribute --run <id>`（sqlite 启用时回放轨迹，定位首个偏离步骤） |

## 9. 版本与兼容

- 清单 `manifest_version`/`protocol_version` 当前均为 `1`；握手校验，不匹配拒绝。
- 协议只做向后兼容新增字段；接收方忽略未知字段（三语言 SDK 已配置）。
- 破坏性变更提升 `protocol_version` 并行支持。
