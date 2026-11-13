# 管线与传输协议设计

> 代码：`core/src/engine/transport/{codec.rs, envelope.rs, server.rs}`、`core/src/engine/remote.rs`。
> 协议规格（对外契约）：[protocol.md](../../reference/protocol.md)。本文讲实现。

## 帧层（codec.rs）

- 帧格式：4 字节**大端**（BE）u32 长度 + JSON 正文（`Envelope`）；单帧上限 16 MiB（超限即断错）。
- `Envelope { v, id, kind, slot, method, trace_id, payload, deadline_ms?, error? }`——控制通道与插件管线共用。
- kind：`hello / hello_ack / request / response / event / failure / cancel`。

## 多路复用（server.rs）

- **PendingMap**：`id → oneshot`，读线程按 id 分发响应——同一连接并发多请求互不阻塞。
- **取消传播**：基座侧请求超时后向插件发 `cancel` 帧（能力协商 `cancel: true`）；插件把对应 `CallContext` 标记取消，长任务轮询 `cancelled()` 提前退出，晚到的响应按 id 丢弃。
- **deadline**：每个请求带绝对时限；SDK 侧 dispatch 前先查（过期直接 `deadline_exceeded` 失败，不发网络）。
- **幂等键**：远端工具调用带 `(run_id, call_id)` 派生键——重试不会重复执行副作用。

## 增量历史（remote.rs LlmProvider）

- 插件声明 `incremental_history` 能力后启用：首次发**定义性全量**（带 `history_base {id, count, defining}`）；此后只发**后缀**（带 `history_base {id, count}`，id 为基准线）。
- 缓存未命中 → 一次全量重发兜底；插件返回 `history_miss` → 同样兜底并重建基准线。
- 并行子运行各持自己的历史线（`parallel_children_keep_their_own_history_lines` 测试锚定）。

## 槽位代理语义（remote.rs）

11 个 `Remote*` 代理（`RemoteContextAssembler` / `RemoteHook` / `RemoteStateStore` / ...）统一实现：

- 超时（`limits.llm_timeout_ms` 等）+ 重试（`llm_retries`，幂等键保护）+ 熔断（连续失败短路）。
- **RemoteHook 合并语义**：`on_llm/on_context` 返回**只替换提供的字段**（messages/tools/status_bar）——未提供的保留（测试锚定 tools 不丢）。
- **fail-closed 代理**（permission/evals/state_store）：插件失败 → 拒绝/判失败，不降级。
- 流式：`LlmDelta` 经同一连接回推（`streaming_llm_deltas_arrive_before_the_response` 锚定顺序）。

## 测试锚点（pipeline_it.rs / engine_it.rs 摘要）

多路复用并发、增量后缀、历史未命中兜底、远端工具超时→错误结果、超时调用的插件侧取消、幂等键、流式顺序、required context 失败传播、远端 state_store 大检查点拒绝。
