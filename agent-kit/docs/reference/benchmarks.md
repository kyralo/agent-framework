# 性能基准参考

> 12 个功能维度实测(release 构建);复现:`cargo run --release --example full_bench`。
> 本文件是基准数字的唯一权威来源——其他文档引用请指回此处。

## 核心指标

| 维度 | 指标 | 实测 |
|---|---|---|
| 管线往返 | p50 / p99(100B×500 次) | 27–54 µs / 197–380 µs(多次测量波动) |
| 增量历史 | 线上字节占比(10 步×2KB) | 40%(161KB→64KB);hook 只改 system 时增量不退化(head-skip) |
| context 增量 | 10 步追加的 `context.assemble` 线上消息条数 | 11 vs 全量 65（-83%）；`context_delta_it` |
| 大结果溢盘 | 上下文缩减(200KB 后) | ↓99.9%(200,026→178 字符) |
| 并行工具 | 4×150ms 加速比 | 4.0×(601ms→151ms) |
| RBAC | 单次裁决 | 143–410 ns(机器噪声内) |
| 事件总线 | 3K 事件发布(1ms 慢订阅者在场) | 1.9 ms(满队丢弃,发布不阻塞) |
| 检查点(file) | 热加载(偏移索引) | 333 µs |
| 评审门 | 1 轮修订 | 190 µs |
| delegate | 2 并行子运行 | 251 µs |
| 安全握手 | 口令校验+握手 | 180 µs |
| 上下文压缩 | 预算 400×6 步触发 | 5 次 |

## TLS 多路复用 spike（P0-3，非生产路径）

| 维度 | 实测 |
|---|---|
| 独立 TLS I/O driver（非阻塞 rustls + 明文 channel） | 6 个并发 250ms 请求 **252ms** 完成（串行基线 1.5s） |
| 复现 | `cargo test --all-features --features test-tls --test tls_multiplex_spike -- --nocapture` |

该 driver 已生产化接入 `PluginConn`（Unix）：TLS 插件连接可多路复用，`tls_it` 覆盖双在途重叠；跨平台 poll（mio/WSAPoll）仍是后续项，非 Unix TLS 退回串行；心跳/重连已落地（见协议参考 / `AGENT_KIT_HEARTBEAT_MS`）。

## P0-3 混沌演练（脚本）

| 演练 | 通过判据 | 实测（2026-12-09，release） |
|---|---|---|
| `kill -9` 基座 + 检查点恢复 | 重启后 `resume` 成功，工具恰好执行一次 | PASS；`tool_calls=1`，note=`['hello']` |
| 15s 控制链路闪断 | 重连重放，run 只执行一次 | PASS；总耗时 24.3s，`llm_calls=1` |

复现：`scripts/p0/kill9_resume.py`、`scripts/p0/control_blip_15s.py`；参数与拓扑见
[scripts/p0/README.md](../../scripts/p0/README.md)。15s 演练用用户态 TCP 代理，
不需要 root/iptables；插件链路不受影响，测的是控制面恢复。

## P0-4 基线（64 并发 / TLS / 10MB / 断连）

> 端到端路径：Python SDK → 控制连接 → Rust 基座 → Python 插件（真实进程）。
> 脚本：`scripts/p0/p0_baseline.py`。下表为开发机 release 构建示例，随机器/负载变化，
> 以脚本输出为准；`--json` 便于入库对比。

| 案例 | 口径 | release 实测（示例） |
|---|---|---|
| 64 并发（明文） | 单控制连接上 64 个并发 `agent.run`；5ms 模型延迟 | 1000–1120 rps；p50 33–46ms，p99 54–62ms |
| 64 并发（内核侧） | `bench_control_concurrency_64`；无 SDK 开销，插件 1ms 并发回复 | 79–92ms；693–807 req/s |
| 64 并发（TLS） | 同上；基座/插件/控制全 TLS（自签名） | 1100–1290 rps；p50 37–49ms，p99 47–89ms |
| 10MB 工具结果（blob） | 10MiB 工具结果；`result_ref_bytes=65536` | run 0.109–0.117s；第二次模型调用上下文 181 字符；工具消息 154B |
| 1s 控制断连 | 代理切断 1s；SDK 重连重放 | 恢复约 2.05s；`llm_calls=1` |

复现：

```bash
cargo build --release --locked
scripts/p0/p0_baseline.py --base core/target/release/agent-kit
# 一次跑完 P0-3/P0-4：
scripts/p0/run_all.sh
```

解读：

- 64 并发是**单控制连接**的多路复用，不是 64 条连接；包含 Python SDK/插件开销，
  不是纯内核微基准（内核微基准见 `core/tests/bench.rs`）。
- TLS 组不承诺“与明文持平”：本组 TLS 有时反而略快，属于小样本/调度噪声；
  稳定结论应看多次运行的 p99 与吞吐区间。
- 10MB 组验证生产路径：工具结果溢盘为引用，第二次模型调用只看到 154B 摘要，
  避免 10MiB 内联进上下文/检查点。
- 断连组验证控制面恢复：模型只执行一次，SDK 用原请求 id 重放；15s 版本见
  `scripts/p0/control_blip_15s.py`。

## 与同类框架量级对比

编排开销微秒级 vs LangChain/LangGraph 毫秒级(第三方 RAG 基准 ~10/14ms,量级参考)。优势:开销低、延迟稳、故障隔离(插件崩溃不影响内核)、语言无关(单内核+薄 SDK);劣势在生态与能力完整度,而非速度。

## 基准使用

```bash
cd core
cargo test --release --test bench -- --ignored --nocapture     # 6 个回归基准(纳入退化检测)
cargo run --release --example full_bench > results.json        # 12 维度完整报告(JSON)
```

退化阈值建议:管线 p50 > 200µs、并行加速比 < 3.0×、增量占比 > 50% 时回归失败。


## 中文支持基准

- RAG 分词:CJK 2-gram(无词典中文检索标准做法)——"架构"可命中"推荐系统架构设计文档"
- 分块:句号强制段落边界;短中文内容不被丢弃(非空即收)

## 可靠性机制(非数值)

- 断路器:滑动窗口 10 次失败率 ≥60% 打开 → 30s 冷却半开探测
- LLM 重试:指数退退(默认 3 次,`limits.llm_retries` 可配)
- 降级链:fallback_to 插件链式降级,builtin 兜底
- BlobStore GC:启动时扫活跃 run 引用,删孤儿溢盘文件
