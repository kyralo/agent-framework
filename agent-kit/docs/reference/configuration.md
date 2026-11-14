# 配置参考

> manifest.toml 与环境变量的完整参考。清单是声明式配置的唯一来源;环境变量只管运行时行为。
> 清单格式:**TOML 为主**(`.toml`),`.json` 按扩展名兼容,无扩展名时按内容嗅探。
> 校验:`agent-kit validate --manifest m.json`(一次性报全部问题)。

## manifest.toml 顶层

| 字段 | 类型 | 默认 | 说明 |
|---|---|---|---|
| `manifest_version` | u32 | 必填 | 当前 1 |
| `protocol_version` | u32 | 必填 | 当前 1;握手校验 |
| `pipeline.listen` | string | `127.0.0.1:7878` | serve 监听地址 |
| `pipeline.metrics_port` | u16 | 不启用 | Prometheus /metrics 端口（env `AGENT_KIT_METRICS_PORT` 优先） |
| `pipeline.connect_timeout_ms` | u64 | 5000 | 控制连接握手等插件超时 |
| `limits.*` | 见下 | | 引擎硬限制 |
| `profiles.*` | map | default 缺省 | 运行描述 |
| `roles.*` | map | 无 | RBAC 角色表 |
| `layers.<layer>.<module>` | map | 启用+默认内置 | 模块配置 |

## limits(引擎强制)

| 字段 | 默认 | 说明 |
|---|---|---|
| `total_steps` | 32 | 运行树(含所有子运行)最多调用模型次数 |
| `max_depth` | 3 | delegate 最大嵌套深度 |
| `run_timeout_ms` | 0 | 一次运行总时限(0 不限) |
| `llm_timeout_ms` | 120000 | 远程模型单次调用超时 |
| `parallel_tools` | 4 | 同一步只读工具/delegate 并行上限(1=串行) |
| `context_budget` | 24000 | 上下文字符预算(≈4 字符/token;0 不限) |
| `result_ref_bytes` | 65536 | 工具结果溢盘阈值(0 关闭) |

## profiles

| 字段 | 默认 | 说明 |
|---|---|---|
| `system_prompt` | 无 | 系统提示 |
| `tools` | 全部 | 工具白名单(含 delegate;空数组=无工具) |
| `max_steps` | 8 | 本 profile 单次运行步数上限 |
| `roles` | 无 | RBAC 角色指派(与 run 请求 roles 取并集) |
| `review.critic` | 无 | 评审门:critic profile 名 |
| `review.max_revisions` | 2 | 修订次数硬顶 |
| `compression` | breadth | 任务相关性:breadth/depth/inspiration |
| `eval.expect` | 无 | 运行结束自动评测的期望值（内置 evaluator 前缀规则 + `judge:` LLM-as-judge） |
| `eval.require_pass` | false | 为 true 时评测未通过会使该 run 失败（流水线回归门） |
| `llm` | 无 | 该 profile 的模型（llm 槽位带 `model` 标签的扩展名，或 "builtin"）；未声明用全局主模型。`"builtin"` 是保留名——显式选内置 echo 模型；llm 扩展的 `model` 标签不得使用它（validate 直接拒绝，否则该扩展永远选不中） |
| `eval.expect` | 无 | 运行结束自动评测的期望值（内置 evaluator 前缀规则） |
| `eval.require_pass` | false | 为 true 时评测未通过会使该 run 失败（流水线回归门） |

## llm 降级链(fallback_to)

llm 扩展声明失败后按序尝试的插件链(链尾 builtin 兜底):

```toml
[[layers.capability.llm.extensions]]
plugin = "openai"
mode = "replace"
required = true
fallback_to = ["anthropic", "ollama-local"]
fallback = "builtin"
```

链上插件不占 llm 槽位(单实现基数不变),也**不要求**声明在任何槽位的 extensions——名字出现在 `fallback_to` 中即可经管线握手,并作为可选插件参与接入等待(`connect_timeout_ms` 内未连上会打印日志,装配时按序跳过缺失的链节点降级到链尾)。拼错的链上插件名会在接入等待日志里现形。

## roles(RBAC)

```toml
[roles.角色名]
allow = ["..."]
ask = ["..."]
deny = ["..."]
```

条目:显式工具名 / `read`/`write`/`dangerous`(副作用等级)/ `*`(通配)。裁决:特异性 显式名>等级>通配;同级取最严 deny>ask>allow;无命中默认拒绝。

## layers 模块

| 模块 | 层 | 可选内置 | 可关 |
|---|---|---|---|
| `llm` | capability | echo | 否 |
| `tools` | capability | clock | 否 |
| `context` | capability | **budget**(默认)/simple | 否 |
| `memory` | capability | in_memory | 是 |
| `planner` | capability | noop | 是 |
| `permission` | policy | read_only(默认)/**rbac** | 否 |
| `hooks` | policy | logging | 是 |
| `tracer` | policy | stderr | 是 |
| `evals` | policy | contains | 是 |
| `state_store` | foundation | in_memory(默认)/file/**sqlite** | 否 |
| `sandbox` | foundation | deny(默认)/local | 是。`config.workdir`（可选，非空字符串）设定文件三件套/coding 的工作区根 |

模块通用字段:`enabled`(默认 true)、`builtin`(选内置实现)、`extensions`(扩展注册:插件名+mode+`required`+`fallback`)、`config`(内置实现私有配置)。context 槽位额外支持 `summarizer`(`echo` 默认/`llm`——layered 内置的摘要器选择,其余槽位填了报错)。`summarizer: "llm"` 把压缩交给当前模型层(调用计入 LlmUsage 事件与 metrics;echo 内置模型下摘要无压缩价值,接真实模型层后使用)。

### tools.builtin = "mcp"

```toml
[layers.capability.tools]
builtin = "mcp"

[layers.capability.tools.config]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-everything"]
default_side_effect = "write"          # read/write/dangerous；默认 write
side_effects = { search = "read" }     # 按发现的工具名覆盖
```

MCP server 经 stdio 启动并完成 initialize/tools/list；发现工具按 `side_effects` 覆盖或
`default_side_effect` 分级（写类会走审批）。连接为多路复用（读线程按 JSON-RPC id 分发），
多个工具调用可同时在途。

## 环境变量

| 变量 | 默认 | 作用 |
|---|---|---|
| `AGENT_KIT_TOKEN` | 无 | 启动口令(所有连接握手必带) |
| `AGENT_KIT_BASE` | 自动发现 | 基座二进制路径(SDK 用) |
| `AGENT_KIT_STATE_DIR` | `./.agent-kit-state` | sqlite/file/memory/RAG/blobs 存储根 |
| `AGENT_KIT_WORKDIR` | 当前目录 | 文件三件套工作区根(拒绝越界) |
| `AGENT_KIT_RAG` | off | `on` 注册检索工具 |
| `AGENT_KIT_MEMORY` | off | `on` 注册记忆工具 |
| `AGENT_KIT_SKILLS_DIR` | 不启用 | Skills 扫描目录 |
| `AGENT_KIT_METRICS_PORT` | 不启用 | Prometheus /metrics 端口 |
| `AGENT_KIT_METRICS_BIND` | 127.0.0.1 | /metrics 绑定地址——指标无认证，仅容器内部网络抓取时设 0.0.0.0（不要发布到宿主机） |
| `AGENT_KIT_TOKENS` | 不启用 | 多令牌认证（逗号分隔；任一命中即可连接） |
| `AGENT_KIT_TLS_CERT` / `AGENT_KIT_TLS_KEY` | 不启用 | TLS 证书/私钥 PEM 路径——设置后监听升级为 TLS（SDK 用 tls 选项连接）；配置无效时基座启动失败（fail-closed） |
| `AGENT_KIT_BLOB_TTL_MS` | 604800000（7 天） | blob GC 的引用存活窗口（全后端） |
| `AGENT_KIT_BLOB_GC_INTERVAL_SECS` | 3600 | blob GC 周期（0 = 仅启动一次） |
| `AGENT_KIT_EVENT_RETENTION_DAYS` | 30 | 本地事件日志保留天数（0 = 永久） |
| `AGENT_KIT_AUDIT_LOG` | 不启用 | 审计日志 JSONL 路径（治理事件落盘） |
| `AGENT_KIT_AUDIT_MAX_BYTES` | 16777216 | 审计日志单文件上限（超限滚动到 .1） |
| `AGENT_KIT_METRICS_REQUIRED` | off | `1` 时 /metrics 绑定失败 → 基座启动失败（fail-closed） |
| `AGENT_KIT_LOG_FORMAT` | 文本 | `json` 结构化日志 |
| `AGENT_KIT_SANDBOX_TIMEOUT_MS` | 10000 | local 沙箱执行超时 |
| `AGENT_KIT_CODING` | off | `on` 注册 git_status/git_diff/git_commit + code_search |
| `AGENT_KIT_CONTEXT_BUDGET` | 24000 | 上下文预算(清单字段优先生效) |
