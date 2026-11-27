# 性能基准参考

> 12 个功能维度实测(release 构建);复现:`cargo run --release --example full_bench`。
> 本文件是基准数字的唯一权威来源——其他文档引用请指回此处。

## 核心指标

| 维度 | 指标 | 实测 |
|---|---|---|
| 管线往返 | p50 / p99(100B×500 次) | 27–54 µs / 197–380 µs(多次测量波动) |
| 增量历史 | 线上字节占比(10 步×2KB) | 40%(161KB→64KB);hook 只改 system 时增量不退化(head-skip) |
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

## 与同类框架量级对比

编排开销微秒级 vs LangChain/LangGraph 毫秒级(第三方 RAG 基准 ~10/14ms,量级参考)。优势:开销低、延迟稳、故障隔离(插件崩溃不影响内核)、语言无关(单内核+薄 SDK);劣势在生态与能力完整度,而非速度。

## 基准使用

```bash
cd core
cargo test --release --test bench -- --ignored --nocapture     # 5 个回归基准(纳入退化检测)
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
