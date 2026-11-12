# Agent Kit 快速入门

5 分钟跑通你的第一个 Agent。

## 前提

- Python 3.8+（或 Java 17+ / Node 18+）
- Rust 工具链（仅首次需要；后续 pip install 后不需要）

```bash
# 安装 Rust（如果没有）
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

## 30 秒：编译基座

```bash
git clone <repo> && cd agent-kit
(cd core && cargo build --release)
```

## 1 分钟：写你的第一个 Agent

```python
# my_agent.py
from agentkit import AgentKit, PluginRuntime, OpenAIAdapter

# 1. 接模型（OpenAI / Ollama / vLLM 均可）
llm = OpenAIAdapter(
    base_url="http://localhost:11434/v1",  # 或 https://api.openai.com/v1
    model="llama3",
)

# 2. 定义工具
from agentkit.models import ToolSpec, ToolResult
from agentkit.spi import Tool

class GetTime(Tool):
    def spec(self):
        return ToolSpec(name="get_time", description="Get current time",
                        parameters={"type": "object", "properties": {}},
                        side_effect="read", timeout_ms=2000)
    def invoke(self, ctx, args):
        import time
        return ToolResult.ok(f"Current time: {time.strftime('%H:%M:%S')}")

# 3. 启动 Agent
plugin = PluginRuntime("my-first-agent", llm=llm, tools=[GetTime()])
with AgentKit(
    manifest="manifest.quickstart.toml",
    plugin=plugin,
    base="core/target/release/agent-kit",
).start() as kit:
    result = kit.run("What time is it?")
    print(result.answer)
```

```toml
# manifest.quickstart.toml
manifest_version = 1
protocol_version = 1

[[layers.capability.llm.extensions]]
plugin = "my-first-agent"
mode = "replace"
required = true

[[layers.capability.tools.extensions]]
plugin = "my-first-agent"
mode = "add"
required = true
```

```bash
python3 my_agent.py
# 输出: The current time is 14:23:45.
```

## 2 分钟：加上规划与反思

```toml
# manifest.plan.toml — 加上 profiles
manifest_version = 1
protocol_version = 1

[profiles.writer]
system_prompt = "You are a helpful spec writer."
max_steps = 8

[profiles.writer.review]
critic = "critic"
max_revisions = 2

[profiles.critic]
system_prompt = "You are a strict reviewer."
max_steps = 3

[[layers.capability.llm.extensions]]
plugin = "my-first-agent"
mode = "replace"
required = true

[[layers.capability.tools.extensions]]
plugin = "my-first-agent"
mode = "add"
required = true
```

```python
# 引擎自动提供 todo_write（规划）、delegate（多智能体）、评审门（反思）
result = kit.run("Write a spec for a REST API", profile="writer")
# 模型会用 todo_write 规划步骤、调 delegate 分工、答案经 critic 审查后返回
```

## 3 分钟：接 MCP 工具生态

```python
# MCP client 内置于引擎 — 连任何 MCP server 即获得其全部工具
# 基座启动后自动注册（见 manifest 的 tools.builtin = "mcp"）
```

```toml
[layers.capability.tools]
builtin = "mcp"

[layers.capability.tools.config]
command = "npx"                     # MCP server 启动命令
args = ["-y", "@modelcontextprotocol/server-everything"]
default_side_effect = "write"       # 未列出的工具按写类走审批（read/write/dangerous）
# side_effects = { search = "read", fetch = "read" }   # 按工具名覆盖
```

> MCP 工具默认按 `write` 副作用处理（server 可能修改外部状态）；只读工具请在
> `side_effects` 里显式标 `read`，否则 read_only 策略会要求审批。

## 示例清单的权威顺序

- **生产示例**：`ops-agent-py/manifest.toml`、`ops-agent-ts/manifest.toml`、`ops-agent-demo/manifest.toml`（RBAC + sqlite + 真实插件）。
- **SDK / 测试夹具**：`manifest.py.json`、`manifest.ts.json`、`manifest.paradigm-*.json`（最小演示，不含 RBAC/持久化）。
- 两者用途不同，不要互相替代；学习生产配置以 `ops-agent-*` 为准。

## 4 分钟：持久化与监控

```toml
[limits]
total_steps = 16

[layers.foundation.state_store]
builtin = "sqlite"
```

```bash
# 启动时开 Prometheus 指标
AGENT_KIT_METRICS_PORT=9090 agent-kit serve --manifest manifest.toml
curl http://localhost:9090/metrics
```

## 5 分钟：四范式流水线

```bash
# 跑完整的 Planning → Tool Use → Multi-agent → Reflection demo
AGENT_KIT_BASE=core/target/release/agent-kit \
python3 sdk-python/demo/paradigm_app.py --manifest manifest.paradigm-py.json
```

## 常用命令

```bash
# 校验清单
agent-kit validate --manifest manifest.toml

# 纯 Rust 模式（不需要 SDK）
agent-kit run "hello" --manifest manifest.minimal.json

# 查看状态
kit.status()  # {"status": "ready", "in_flight": 0, "events_total": 42, ...}

# 启用监控
AGENT_KIT_METRICS_PORT=9090 agent-kit serve ...

# SQLite 持久化（清单里选 sqlite）
AGENT_KIT_STATE_DIR=./data agent-kit serve ...
```

## 下一步

- [README.md](../../README.md) — 完整架构与配置
- [docs/protocol.md](../reference/protocol.md) — 管线协议规范
- [docs/interfaces.md](../reference/interfaces.md) — 全部接口汇总
- [sdk-python/demo/](../../sdk-python/demo/) — 示例代码
- [TODO_PLAN.md](../../TODO_PLAN.md) — 路线图
