# 工具与沙箱设计

> 代码：`tool_registry.rs`、`defaults/tools.rs`、`files.rs`、`coding.rs`、`exec.rs`、`mcp.rs`、`skills.rs`。
> 开发指南（怎么写工具）：[tool-development](../../guides/tool-development.md)。本文讲机制与边界。

## ToolRegistry

- 注册去重 + **保留名拒绝**（`delegate`/`delegate_result` 引擎自留）。
- `specs_for(profile, ctx)`：按 profile 白名单过滤 → 权限 Deny 隐藏（"看不见即不可用"）→ 超过 20 个工具自动切**索引模式**（只带 name+description，`tool_detail` 按需取全参数）。
- 本地工具经 `invoke_with_timeout` 硬超时；远端工具超时由管线 deadline 承担。

## 文件三件套（files.rs）

- 路径约束：拒绝绝对路径与 `..`；工作区根优先级：manifest `[sandbox.config] workdir`（validate 校验非空字符串）> `AGENT_KIT_WORKDIR` > 进程 cwd；与 coding 工具共用同一 `Workspace`（per-Runtime 注入，构造时解析规范化根）。
- `file_edit` 唯一匹配否则报错并列候选（防呆）；`file_read` 支持 offset/length（大文件分段）。
- 边界：目标路径 canonicalize 最深已存在祖先 + 规范化前缀断言（悬空链接拒绝跟随，防逃逸）；校验与写入非原子（TOCTOU 残留，见[已知限制](../../process/known-limitations.md)）。

## coding 包（coding.rs，`AGENT_KIT_CODING=on`）

- git 三件套 `git_status/git_diff/git_commit` + `code_search`（跳过 .git/target/node_modules 与全部符号链接、超大文件）。
- **shell 注入防御**：所有参数与工作区路径经 `sh_quote`（POSIX 单引号转义）——测试用 `/tmp/x'; rm -rf / #` 验证中和；fake Sandbox 调用点测试验证真实下发的命令已转义（仅测 helper 会漏掉调用点回归）。
- **沙箱路由**：功能沙箱（local/远端扩展）在位时 git 命令经 `Sandbox::exec`；deny/未配 → 直接执行（RBAC/审批管控）。装配日志如实声明覆盖面。

## run_command（exec.rs）

- 仅当沙箱在位（local 或插件）才注册；side_effect = **Dangerous** → 权限 Ask → 挂起审批。
- **工作区**：local 内置沙箱时命令自动前置 `cd '<workdir>' &&`（sh_quote 转义，与文件/coding 同一根）；**远端沙箱不前置**——目录语义由插件定义（README 已注明）。
- 超时与输出上限内置。

## MCP 客户端（mcp.rs + mcp_http.rs）

- `tools.builtin = "mcp"` + `config {command, args, env, side_effects, timeout_ms}`；基座拉起子进程并把 `config.env` 逐项注入其环境（GitHub/Slack 等 server 靠 env 传 token）。
- PendingMap 按 JSON-RPC id 多路复用；stderr 转发到 `elog!`（JSON 日志模式不污染）。
- 工具名**直接使用 MCP server 返回的 `name`**（不加前缀）；`side_effects` 按工具覆盖默认值；stdio Drop 时 shutdown 优雅关停。
- HTTP 模式走 Streamable HTTP（2025-03-26）：`POST` JSON-RPC，响应解析 JSON 或 SSE（真正解 chunked）；`Mcp-Session-Id` 与协商后的 `MCP-Protocol-Version` 自动回传；HTTPS 用 webpki 根 + 可选 `ca_pem`；非回环强制 HTTPS + bearer token；每请求一条连接（并发无需共享读线程）。
- manifest 校验：command 必填、args 全字符串、side_effects 值域。

## Skills（skills.rs）

- `AGENT_KIT_SKILLS_DIR` 扫描一次缓存；`skill_load` 渐进披露——目录清单进系统提示，按需加载全文。

## 安全边界汇总

| 能力 | 边界机制 | 不覆盖 |
|---|---|---|
| file_* | 路径约束 + canonicalize 前缀断言 | 校验与写入非原子（TOCTOU） |
| git_* | sh_quote + 沙箱路由（若在位） | deny/未配沙箱时直接执行（RBAC 管控） |
| run_command | 沙箱 exec + Dangerous 审批 | 沙箱自身的逃逸防护取决于实现 |
| code_search | 只读扫描（跳过符号链接/超大文件） | 不经沙箱（无命令执行） |
