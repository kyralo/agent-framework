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
| `max_tokens_per_run` | 0 | 整棵运行树最多消耗的 token（provider 上报口径；0 不限） |
| `max_cost_usd_per_run` | 0 | 整棵运行树最多消耗的成本（美元；0 不限；需 profile.pricing 才能计算） |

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
| `model_params` | 无 | 采样参数：`temperature` / `top_p` / `max_tokens` / `stop` / `tool_choice` / `reasoning_effort` / `parallel_tool_calls`；adapter 映射到 provider 字段 |
| `output_schema` | 无 | 结构化输出 JSON Schema：引擎在最终答案上校验，失败给模型一次纠正轮，再失败该 run 失败 |
| `pricing` | 无 | 成本预算计价：`input_per_1k` / `output_per_1k` / `cached_input_per_1k`（美元/1000 token）；未配置成本按 0 |
| `eval.expect` | 无 | 运行结束自动评测的期望值（内置 evaluator 前缀规则） |
| `eval.require_pass` | false | 为 true 时评测未通过会使该 run 失败（流水线回归门） |

示例：

```toml
[profiles.extractor]
system_prompt = "Extract the ticket fields as JSON."
model_params = { temperature = 0.0, max_tokens = 512 }
output_schema = { type = "object", properties = { name = { type = "string" }, priority = { type = "integer" } }, required = ["name"] }

[profiles.extractor.pricing]
input_per_1k = 0.0025
output_per_1k = 0.01
cached_input_per_1k = 0.00125
```

`output_schema` 的校验在引擎侧完成：模型输出不是合法 JSON / 不符合 schema 时，引擎回填 schema 错误并给一次纠正轮；再次失败该 run 以 `structured output` 失败。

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
| `tracer` | policy | stderr/otlp（设置 `OTEL_EXPORTER_OTLP_ENDPOINT` 自动选 otlp） | 是 |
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
`default_side_effect` 分级（写类会走审批）。stdio 连接为多路复用（读线程按 JSON-RPC id 分发），
多个工具调用可同时在途。

HTTP 模式（MCP Streamable HTTP，协议 `2025-03-26`；响应支持 JSON 与 SSE）：

```toml
[layers.capability.tools]
builtin = "mcp"

[layers.capability.tools.config]
url = "https://mcp.example.com/mcp"
bearer_token_env = "MCP_TOKEN"          # 从环境变量读 Bearer token（推荐）
protocol_version = "2025-03-26"         # 可选
timeout_ms = 30000                      # 可选
# headers = { "X-Tenant" = "team-a" }   # 可选；禁止 Host/Content-Length/Connection/Content-Type
# ca_pem = """-----BEGIN CERTIFICATE-----..."""   # 私有 CA（PEM 文本）
```

安全约束：非回环地址必须 `https://` 且提供 `bearer_token_env`（或 `headers.Authorization`）；
`http://` 仅允许 localhost/127.0.0.1/::1（本地 sidecar）。`command` 与 `url` 二选一。
HTTP 每次请求一条连接（天然并发，暂无连接池）；不支持旧版 HTTP+SSE 的独立 GET 事件流
（server→client 的 sampling/elicitation 未接）。

### policy.guardrails = "rules"

```toml
[layers.policy.guardrails]
builtin = "rules"                       # 默认；也可只用 extensions

[layers.policy.guardrails.config]
stages = ["input", "llm_output", "tool_args", "tool_result"]  # 默认全阶段
deny_substrings = ["ignore previous instructions"]            # 大小写不敏感
deny_tools = ["shell"]                                        # 工具名
max_input_chars = 200000
max_output_chars = 200000                                     # llm_output + tool_result
```

Guardrails 与 hooks 的语义不同：**fail-closed、并行**。input 拒绝 → run 不启动；
llm_output 拒绝 → run Failed；tool_args / tool_result 拒绝 → 该工具调用返回错误结果、run 继续。
空配置不注册（零开销）；复杂策略（PII/模型分类）用 `guardrails` 槽位扩展，三语言 SDK 均提供
`Guardrail` SPI（单插件内聚合多条规则，内核跨插件并行）。

## 环境变量

| 变量 | 默认 | 作用 |
|---|---|---|
| `AGENT_KIT_TOKEN` | 无 | 启动口令(所有连接握手必带) |
| `AGENT_KIT_BASE` | 自动发现 | 基座二进制路径(SDK 用) |
| `AGENT_KIT_STATE_DIR` | `./.agent-kit-state` | sqlite/file/memory/RAG 存储根；blob 默认在其 `blobs/` 下 |
| `AGENT_KIT_BLOB_DIR` | `<state_dir>/blobs` | 大结果溢盘目录（覆盖默认值）。可指向 tmpfs（如 `/dev/shm/agent-kit-blobs`）只为大载荷提速，sqlite/事件日志仍留在持久磁盘；tmpfs 易失，重启后旧引用不可读（只放可重取的大结果） |
| `AGENT_KIT_WORKDIR` | 当前目录 | 文件三件套工作区根(拒绝越界) |
| `AGENT_KIT_RAG` | off | `on` 注册检索工具 |
| `AGENT_KIT_MEMORY` | off | `on` 注册记忆工具 |
| `AGENT_KIT_SKILLS_DIR` | 不启用 | Skills 扫描目录 |
| `AGENT_KIT_METRICS_PORT` | 不启用 | Prometheus /metrics 端口 |
| `AGENT_KIT_METRICS_BIND` | 127.0.0.1 | /metrics 绑定地址——指标无认证，仅容器内部网络抓取时设 0.0.0.0（不要发布到宿主机） |
| `AGENT_KIT_TOKENS` | 不启用 | 多令牌认证（逗号分隔；任一命中即可连接） |
| `AGENT_KIT_TLS_CERT` / `AGENT_KIT_TLS_KEY` | 不启用 | TLS 证书/私钥 PEM 路径——设置后监听升级为 TLS（SDK 用 tls 选项连接）；配置无效时基座启动失败（fail-closed） |
| `AGENT_KIT_HEARTBEAT_MS` | 30000 | 插件连接心跳间隔（毫秒；0 关闭）。仅对握手声明 `heartbeat` 能力的插件生效；连续两个间隔无任何入站帧即断开 |
| `AGENT_KIT_CONTROL_GRACE_MS` | 30000 | 可恢复控制会话（hello 带 `session_id`）断开后的宽限期（毫秒；0 = 关闭，断开即退出）。宽限内 SDK 可重连并用原请求 id 取回未完成结果 |
| `AGENT_KIT_TRACER_QUEUE` | 1024 | 远端 tracer 异步队列长度（1..65536；0/非法按 1024）。满队丢最新，计数见 `agent_kit_tracer_dropped_total` |
| `AGENT_KIT_BLOB_TTL_MS` | 604800000（7 天） | blob GC 的引用存活窗口（全后端） |
| `AGENT_KIT_BLOB_GC_INTERVAL_SECS` | 3600 | blob GC 周期（0 = 仅启动一次） |
| `AGENT_KIT_EVENT_RETENTION_DAYS` | 30 | 本地事件日志保留天数（0 = 永久） |
| `AGENT_KIT_AUDIT_LOG` | 不启用 | 审计日志 JSONL 路径（治理事件落盘） |
| `AGENT_KIT_AUDIT_MAX_BYTES` | 16777216 | 审计日志单文件上限（超限滚动到 .1） |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | 不启用 | 设置后 tracer 自动选内置 `otlp`，向该地址 `POST /v1/traces`（仅 `http://`，缺省 `http://127.0.0.1:4318`） |
| `OTEL_SERVICE_NAME` | `agent-kit` | OTLP resource 的 `service.name` |
| `OTEL_EXPORTER_OTLP_HEADERS` | 无 | OTLP 请求头（`k=v,k2=v2`） |
| `AGENT_KIT_METRICS_REQUIRED` | off | `1` 时 /metrics 绑定失败 → 基座启动失败（fail-closed） |
| `AGENT_KIT_LOG_FORMAT` | 文本 | `json` 结构化日志 |
| `AGENT_KIT_SANDBOX_TIMEOUT_MS` | 10000 | local 沙箱执行超时 |
| `AGENT_KIT_CODING` | off | `on` 注册 git_status/git_diff/git_commit + code_search |
| `AGENT_KIT_CONTEXT_BUDGET` | 24000 | 上下文预算(清单字段优先生效) |
