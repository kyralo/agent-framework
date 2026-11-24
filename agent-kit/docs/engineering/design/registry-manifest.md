# Registry 与 Manifest 设计

> 代码：`core/src/engine/registry/{manifest.rs, slots.rs, assemble.rs}`（合计约 1500 行）。
> 契约参考：[interfaces.md](../../reference/interfaces.md)（槽位表有测试锚定）。

## 槽位定义（slots.rs）

12 个槽位，四个层：

| 层 | 槽位 | 基数 | 模式 | 内置实现 | wired |
|---|---|---|---|---|---|
| capability | llm | 单 | replace | echo | ✅ |
| capability | tools | 多 | add | clock/mcp/read_reference/todo_write/file_* /team_note_*/tool_detail/retrieval_*/memory_*/skill_load/git_*/code_search | ✅ |
| capability | context | 单 | replace | budget/simple/layered | ✅ |
| capability | memory | 单（可选） | replace | in_memory | ✅ |
| capability | planner | 单（可选） | replace | noop | ✅ |
| policy | permission | 单 | replace | read_only/rbac | ✅ |
| policy | hooks | 多 | intercept | logging | ✅ |
| policy | guardrails | 多 | add | rules | ✅ |
| policy | tracer | 单（可选） | replace | stderr、otlp | ✅ |
| policy | evals | 单（可选） | replace | contains | ✅ |
| foundation | state_store | 单 | replace | in_memory/file/sqlite | ✅ |
| foundation | sandbox | 单（可选） | replace | deny/local | ✅ |

`slots::SLOTS` 是静态事实源；`interfaces.md` 的总览表由 `docs_it` 逐行比对（builtins 全集 + wired 状态），分节必须列出全部内置实现。

## Manifest 校验（manifest.rs）

`Manifest::parse`（JSON/TOML）→ `validate()` **一次性报出全部错误**：

- 未知层/槽位/内置实现/模式；单实现槽多扩展（命名模型除外——`model` 标签不占基数）。
- `profiles.*.llm`：必须引用已声明的命名模型；**保留名 `"builtin"` 合法**（显式选内置 echo），但 llm 扩展的 `model` 标签不得使用保留名（会得到永远选不中的死配置，validate 拒绝）。
- MCP builtin 配置：`command` 或 `url` 二选一、`args` 必须全字符串、`side_effects` 值限 read/write/dangerous；HTTP 非回环强制 HTTPS + token。
- guardrails 配置：`stages` 取值、长度上限 > 0、`deny_substrings`/`deny_tools` 全字符串。
- `profile.eval` 需要评测门、`review.critic` 必须存在、`max_revisions ≥ 1`。
- `declared_plugins` 包含 fallback_to 链节点（optional）——supervisor 据此等待插件接入。

## 装配（assemble.rs）

`Runtime::build(manifest, pipeline, frontend)`：

1. **主 llm**：首选扩展已连接 → `RemoteLlm` 降级链（`fallback_to` 顺序 + `fallback=builtin` 链尾内置 + 超时/重试）；未连接 → `missing()`。
2. **命名模型**：带 `model` 标签的扩展逐个装配进 `llm_models`；`profile.llm` 引用但未连接的模型 → 装配期**指名 WARNING**（`llm_for` 回退主模型，分层配置失效必须可见）。
3. **逐槽位** `connected()` / `missing()`：required 或 `fallback=fail` → 装配错误；否则降级内置。失败语义由槽位固定（见下）。
4. **tools 注册**：内置工具（含 `AGENT_KIT_CODING` 门控的 coding 包、`AGENT_KIT_MEMORY` 门控的记忆工具）+ `delegate`/`delegate_result`（保留名，`tool_registry` 拒绝外部注册同名）+ `tool_detail`（索引模式配套）。
5. **沙箱路由**：`sandbox.builtin="local"` 或沙箱扩展已连接 → 注册 `run_command`，coding git 命令经 `Sandbox::exec`；装配日志如实声明"file 工具（工作区约束）与 code_search 不经沙箱"。
6. **状态与事件**：`StateManager::with_sqlite`；本地 sqlite 日志库始终创建（事件流 + run_index + blob 引用日志——内置 sqlite 复用检查点库），Bus 订阅持久化 + 审计（可选，`AGENT_KIT_AUDIT_LOG`）；BlobStore GC 周期线程（journal + TTL + 空日志保护）。

## 失败语义（missing()）

| 语义 | 槽位 | 行为 |
|---|---|---|
| fail-open | context / tracer / hooks | 降级内置继续跑（WARNING） |
| fail-closed | permission / evals / guardrails / state_store | 执行期拒绝/判失败（装配仍可成功，运行期 fail-closed） |
| 错误透传 | planner / memory | 错误作为工具结果给模型决策 |
| 装配失败 | 任何 `required: true` 或 `fallback: "fail"` | `Runtime::build` 返回 Err |

## 测试锚点

- `manifest.rs` 单元测试：MCP 配置校验、保留名拒绝、重复命名模型拒绝、undeclared model 拒绝。
- `engine_it.rs`：`named_model_fallback_is_explicit_in_assembly`（回退行为 + WARNING）、`profile_llm_builtin_routes_to_the_builtin_echo_model`、`reserved_builtin_model_label_is_rejected`。
