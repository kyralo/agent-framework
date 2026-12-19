# 测试策略

> 基线数字的事实来源：[TODO_PLAN](../../TODO_PLAN.md)（仓库根）。本文讲策略与结构。

## 分层

| 层 | 位置 | 数量（debug + test-hooks） | 覆盖 |
|---|---|---|---|
| 单元（lib + bin） | `core/src/**` 内嵌 `#[cfg(test)]` | 166 | manifest 校验/MCP HTTP/guardrails/OTLP/evaluator/guard/budget/schema/会话快照（lib 162 + bin 4） |
| 集成（engine） | `core/tests/engine_it.rs` | 108 | 状态机/委派/取消/黑板/模型路由/沙箱/挂起恢复/运行注册表/guardrails/工具参数校验/会话续接/结构化输出/token+cost 预算/内容块/控制面取消 |
| 集成（管线） | `core/tests/pipeline_it.rs` | 30 | 多路复用/增量历史/超时/幂等/流式/熔断/远程 guardrail/status_bar+usage/工具调用分片 |
| MCP | `core/tests/mcp_it.rs` | 3 | stdio + Streamable HTTP（会话/工具调用） |
| 控制通道 | `core/tests/control_it.rs` | 21 | run/resume/list_runs/status/scratch/shutdown/continue_session/并发 run 端到端 |
| 文档契约 | `core/tests/docs_it.rs` | 9 | 命令存在/链接可解析/槽位表一致/事件数/事件名一致 |
| eval | `core/tests/eval_it.rs` | 4 | CLI 判分/任务集口径 |
| 环境相关 | `core/tests/env_it.rs` | 2 | 依赖 env 的用例（隔离防串扰） |
| bench | `core/tests/bench.rs` | 6（默认 ignored） | 12 维度性能，退化时回归可见 |
| TLS | `core/tests/tls_it.rs` | 5 | TLS 控制/插件连接、插件与控制面多路复用、多令牌认证 |
| 传输语义 | `core/tests/transport_it.rs` | 6 | 握手超时/空闲连接/心跳 ping-pong/无 pong 断开/断线重连 rebind |
| TLS 拆分 spike | `core/tests/tls_multiplex_spike.rs` | 1（unix + test-tls） | TLS 下 I/O driver 多路复用可行性（P0-3） |
| 信号关停 | `core/tests/signals_it.rs` | 1 | SIGTERM/SIGINT 优雅排水并正常退出 |
| 上下文增量 | `core/tests/context_delta_it.rs` | 1 | context.assemble 增量历史 |
| 远端 tracer | `core/tests/remote_tracer_it.rs` | 1 | 异步远端 tracer 不阻塞 span |
| Python SDK | `sdk-python/tests/` | 46（1 个可选 PG 跳过） | 入口/插件管线/evaluate/listRuns/adapters/guardrails/稠密检索/模型参数与 usage/内容块/心跳 |
| TS SDK | `sdk-typescript/test/` | 30 | 同上（node:test）+ listRuns |
| Java SDK | `sdk-java/src/test/` | 42 | 编排/管线/协议/模型 + listRuns |

分文件合计（`grep -c '#\[test\]'` 等实测）：engine_it 108 + pipeline_it 30 + control_it 21 + docs_it 9 + eval_it 4 + mcp_it 3 + env_it 2 + tls_it 5 + transport_it 6 + tls_multiplex_spike 1 + signals_it 1 + context_delta_it 1 + remote_tracer_it 1 + bench 6（ignored）= 198（tests/）+ src 166 = 364；`--all-features --features test-tls` 实跑 358（bench 6 ignored）。

## 特殊策略

### 文档即契约（docs_it.rs）

- 文档中每条 `agent-kit <子命令>` 与二进制 usage 比对——"文档教用户跑不存在的命令"直接红。
- 全部 docs/*.md + 根 README 的相对链接（.md/.svg/.png）必须可解析。
- `interfaces.md` 槽位表与 `slots::SLOTS` 逐行比对（builtins + wired），分节必须列全内置实现。

### 变异验证（防假测试）

关键修复用"临时改回缺陷实现 → 确认测试失败"验证抓错能力：
- `Budget.cancels` 替换语义 → `nested_async_delegate_cancel_propagates_to_grandchildren` 精确失败（d-2 跑完 finished）。
- spawn 失败漏 `fetch_sub` → `spawn_failure_rolls_back_counter_and_marks_entry_failed` 精确失败（计数未归零）。

### 确定性手段

- **闩锁**（`Latch`/`NamedLatch`）：子运行阻塞在确定位置，替代 sleep 赛跑；5s 超时 + `timed_out` 标志断言（回归时显式失败而非挂死 CI）。
- **会合工具**（`WaitForHandle`）：嵌套取消测试先等孙委派注册再 cancel。
- **进程级计数互斥**（`ASYNC_TEST_LOCK`）：异步 delegate 测试串行，避免并行测试互相污染 `running_async_delegates()==0` 断言；归零断言用轮询（finish 与 RAII 递减间的 µs 窗口）。
- **SQLite 锁竞争**：busy_timeout + on_locked 重试；env 依赖用例隔离到 `env_it.rs`。

### test-hooks feature

spawn 失败注入经 `test-hooks`（默认关），CI `--all-features` 开启；CI **两种 feature 组合都跑** test + clippy（防默认分支回归无人看见）。

## 稳定性记录

engine_it 连续压测：15/15 与 12/12、10/10 轮 0 失败（多轮会话中重复验证）。
