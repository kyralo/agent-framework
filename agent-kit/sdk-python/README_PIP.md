# Agent Kit Python SDK

Rust 引擎 + Python SDK,构建 AI Agent。

## 安装

```bash
pip install agent-kit
```

安装时自动编译 Rust 基座并嵌入 wheel——无需单独安装 Rust 工具链（仅构建 wheel 时需要）。

## 快速开始

```python
from agentkit import AgentKit, PluginRuntime, OpenAIAdapter

llm = OpenAIAdapter(base_url="http://localhost:11434/v1", model="llama3")
plugin = PluginRuntime("my-agent", llm=llm)
with AgentKit(manifest="manifest.json", plugin=plugin).start() as kit:
    result = kit.run("Hello!")
    print(result.answer)
```

## 特性

- 零外部依赖（仅标准库）
- OpenAI / Ollama / vLLM 兼容适配器
- 流式输出（llm.delta 增量）
- 多路复用管线（并发工具调用）
- RBAC 角色权限
- 规划（todo_write）/ 反思（review gate）/ 多智能体（delegate + team_note）
- SQLite / file / 内存持久化
- MCP 工具生态（经 Rust 基座）
