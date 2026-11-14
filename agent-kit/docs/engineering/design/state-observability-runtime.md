# 状态 / 可观测 / 运行时设计

> 代码：`engine/state.rs`、`engine/blobs.rs`、`engine/events.rs`、`engine/metrics.rs`、`engine/supervisor.rs`、`engine/circuit.rs`、`defaults/state_store.rs`、`defaults/sqlite_store.rs`。
> 运维视角：[runbook](../../operations/runbook.md)。

## StateManager（state.rs）

统一门面，底层 `StateStore` 契约（in_memory / file / sqlite 三内置，或远端扩展）：

- **检查点**：`save/load(RunState)`——run_loop 每次状态迁移调用。
- **会话草稿区**：`scratch_put/get(session, namespace, value)`——团队黑板、外循环编排状态的存储。上限：单 namespace **64 KiB**（`MAX_NAMESPACE_BYTES`）、单会话 **32 个** namespace（`MAX_NAMESPACES`），超限报 `Storage` 错误（模型可见，可自行清理）。
- **事件持久化**：sqlite 后端额外承担 `save_event`（run_id → 事件流），供 `inspect` 回放与 `attribute` 归因。
- **远端 state_store**：检查点与草稿区走扩展；装配时**额外开一个本地 sqlite 日志库**（事件流 + run_index + blob 引用日志，全后端可用——内置 sqlite 复用检查点库）。

## BlobStore（blobs.rs）

- 工具结果超 `limits.result_ref_bytes`（缺省 64 KiB）→ 写入 `AGENT_KIT_STATE_DIR/blobs/`（缺省 `./.agent-kit-state`），历史留 `ResultRef` 摘要。
- `read_reference` 内置工具按 id 读全文。
- **事件持久化**：发布线程零磁盘 IO——事件经**有界异步队列**（4096）交给写线程落盘；队列满时 `try_send` **丢弃新事件**并告警一次（绝不反压运行线程），进程被强杀时最多丢失队列尾部事件（回放/归因尽力而为，最终一致）。run_index 由 `StateManager::save` 在每次检查点**同步**维护（权威源，(steps,status) 去重，终态清理内存条目）；事件线程不再更新 run_index（队列积压时旧事件会把终态写回 running）。
- **溢盘 note**：窗口丢弃段溢盘为引用的同时，提炼每轮「目标 → 结论」的归档脉络行（`archived_rounds_digest`，git-log 式）前置进同一条 note——脉络在上下文、原文可取回。
- **GC**：后台线程周期执行（`AGENT_KIT_BLOB_GC_INTERVAL_SECS`，缺省 1h），纯 journal + TTL 判定——`StateManager::save` 每次把当前引用刷进本地 blob_refs 表（全后端接线），GC 保留未过 TTL 的引用、删除其余；**空日志保护**：journal 为空时跳过删除（日志库被误删时绝不误清溢盘）。事件日志保留期 `AGENT_KIT_EVENT_RETENTION_DAYS`（缺省 30 天）。

## EventBus（events.rs）

- 15 种事件（枚举 `Event`，数量由 `docs_it` 断言与文档一致）；`publish` 同步分发给订阅者（SyncSender）并写入有界环形日志（`VecDeque<Logged>`，带递增 seq）。
- `mark()` / `since(from)`：控制通道把 run/resume 期间的事件随响应回传给入口；`from < oldest_seq` 说明请求区间已被环绕丢弃（响应注明 events 不完整）。
- 订阅者：Frontend（渲染）、metrics、sqlite 事件持久化。

## Metrics（metrics.rs）

- 全局共享 `Metrics`（`shared_metrics()`）：runs_total/failed/suspended、llm_calls/tokens、tool_calls/errors、pipeline_messages、events_published、connections_active、in_flight。
- `/metrics` 端点：`AGENT_KIT_METRICS_PORT`（优先）或 manifest `pipeline.metrics_port` 设置时由 supervisor 在 Runtime 之前启动（同一共享实例，渲染即真实数据）；**仅监听 127.0.0.1**；仅 `GET /metrics` 200，其余 404/405（测试锚定）。

## Supervisor（supervisor.rs）

- `serve_base`：控制通道 + 插件管线双 TCP；声明插件 `wait_for`（connect_timeout 内未到齐的逐个告警）→ `Runtime::build`。
- **优雅关停**：SIGTERM/SIGINT → `draining=true`（拒绝新任务）→ 等待 `in_flight + running_async_delegates()` 归零，上限 30s grace → 强退。
- `--exit-on-stdin-eof`：入口进程退出（管道关闭）时基座随之退出，防孤儿进程。

## CircuitBreaker（circuit.rs）

滑动窗口 + 失败率阈值 + 冷却期三参数（llm 代理用 `new(10, 0.6, 30s)`：最近 10 次失败率 ≥60% 则打开 30 秒）。打开期间调用快速失败（走降级链/内置），冷却后半开试探。避免插件僵死时每步都等满超时。
