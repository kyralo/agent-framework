# Agent Kit 工业落地计划清单

> 依据性能评估、差距分析与《深入理解 AI Agent》要点对照制定。
> ✅ 已完成 · 🔨 进行中 · ⬜ 未开始

---

## 测试基线（对账口径）

| 目标 | 数量 | 命令 |
|---|---|---|
| Rust | 364 个 `#[test]`（src 166 + tests 198，其中 6 个 bench 默认 ignored，实跑 358 with test-tls；默认 features 由 CI 单独跑） | `cd core && cargo test --all-features --features test-tls` |
| Python SDK | 46（1 个可选 PG 测试在无 `PG_DSN` 时跳过） | `cd sdk-python && python -m unittest discover -s tests` |
| TypeScript SDK | 30 | `cd sdk-typescript && npm test` |
| Java SDK | 42 | `cd sdk-java && mvn test` |

> 此前口头/文档自述的“177”“26/25/35”都是旧快照；以本表与 CI 实际输出为准（CI：`.github/workflows/ci.yml`）。性能数字以 [benchmarks](docs/reference/benchmarks.md) 为唯一权威来源。

## 剩余项分类（R16 盘点）

| 类别 | 项 |
|---|---|
| 目标（需求触发） | 内置 embeddings API · 成本聚合报表 · Maven/npm/多平台 CI · 插件脚手架 CLI · Cursor token 基准验证 · Anthropic/Gemini 的 TS/Java 原生适配 |
| 已交付（近期） | 层 4 归档摘要 · delegate 结果验证 · BM25/RRF · budget_reclaim · PostgreSQL state_store 扩展示例 · TLS 插件多路复用 · 插件心跳/断线重连 · 控制面并发与单 run 取消 · 控制连接重连 + 请求幂等 + `agent.attach` 事件补发（三语言 SDK） · P0-3 kill -9/15s 闪断演练 + P0-4 四组基线（`scripts/p0/`） · 远端 tracer 异步队列 + `AGENT_KIT_BLOB_DIR` 独立溢盘目录 + `context.assemble` 增量历史（三语言 SDK） |
| 延期/边界 | 非 Unix TLS 插件/控制面串行回退（known-limitations） · 插件进程沙箱 · 跨进程 agent · 管线二进制编码 · 前端多实现（Web UI 契约） |
| 非目标（product-overview 边界） | 多实例水平扩展 · 多租户隔离与计费 · K8s Operator/Helm · Web 监控面板实现 · 异步运行时迁移 |

## 已完成的能力基线

### 引擎机制（26 项）
| 能力 | 状态 | 基准 |
|---|---|---|
| 管线多路复用 + 取消 + 流式 + 并行工具 | ✅ | p50 27–54µs（见 benchmarks），加速比 4.0× |
| 增量历史传输（defining 消歧 + 按 run 分槽） | ✅ | 线上字节 40%（161KB→64KB，见 benchmarks） |
| 大结果溢盘 + 上下文预算压缩 | ✅ | 上下文缩减 99.9% |
| RBAC 角色权限（特异性裁决 + 工具隐藏 + 传播） | ✅ | 单次裁决 326ns |
| 反思评审门（critic delegate + PASS 协议） | ✅ | 1 轮修订 190µs |
| 规划待办板（todo_write + Planner 种子化） | ✅ | 检查点保存 |
| 多智能体（delegate + 团队笔记 + 共享黑板） | ✅ | 并行子运行 |
| 四格式记忆（Simple/Enhanced/JsonCard/Advanced） | ✅ | 实体消歧 + 遗忘 |
| RAG 检索（TF-IDF + 余弦 + SQLite） | ✅ | 零依赖 |
| SQLite checkpointer（WAL + 事务 + 事件存取） | ✅ | 重启恢复 |
| File checkpointer（增量追加 + 偏移索引） | ✅ | 热加载 333µs |
| 断路器（滑动窗口 + 半开探测） | ✅ | 接入 RemoteLlm |
| Prometheus /metrics（11 项指标 + HTTP） | ✅ | 后台线程 |
| MCP stdio client（工具发现 + 注册） | ✅ | JSON-RPC |
| 优雅关停（SIGTERM + draining + 30s 超时） | ✅ | |
| LLM 重试（指数退避）+ Token 成本追踪 | ✅ | LlmUsage 事件 |
| 健康检查（agent.status） | ✅ | 三 SDK 支持 |
| 结构化 JSON 日志 + CLI inspect 骨架 | ✅ | |
| 事件总线（有界 + per-subscriber + 环绕告警） | ✅ | 3K 事件 1.9ms |
| 控制连接实时事件推送 | ✅ | |
| 四范式流水线 demo（三语言） | ✅ | e2e 13 场景 |

### SDK 层
| 语言 | 测试 | OpenAI adapter | 状态 |
|---|---|---|---|
| Java | 41 | ✅ | ✅（含 TLS 插件握手 + 控制连接重连测试） |
| Python | 45 | ✅ 零依赖（另含 Anthropic / Gemini 原生适配器） | ✅ + wheel 打包（含 TLS 插件握手 + 控制重连 + PG 可选集成测试） |
| TypeScript | 29 | ✅ | ✅（含 TLS 插件握手 + 控制连接重连测试） |

### 基础设施
| 项 | 状态 |
|---|---|
| Dockerfile（多阶段 Rust 构建） | ✅ |
| docker-compose（基座+PG+Prometheus+Grafana） | ✅ |
| QUICKSTART.md（5 分钟上手） | ✅ |
| 性能基准报告（12 维度） | ✅ |
| 用户流程图（10 个流程） | ✅ |
| PDF 要点对照报告（28 项 + 行动清单） | ✅ |

---

## Phase 0 · PDF《深入理解 AI Agent》要点落地

> 来源：agent-kit-insights.html · 按 P0(阻塞)/P1(重要)/P2(改善)排序

### P0-A 文件编辑三件套（§5.1.8）
| 任务 | 状态 | 说明 |
|---|---|---|
| `file_read` 工具（读文件，带偏移/长度，只读） | ✅ | 通用 Agent 最大功能缺口 |
| `file_edit` 工具（精确旧串替换，唯一匹配否则报错+候选） | ✅ | 防呆设计：Poka-yoke |
| `file_write` 工具（整文件写，需审批） | ✅ | RBAC write 副作用 |
| 路径白名单（AGENT_KIT_WORKDIR，拒绝绝对路径与 `..` 逃逸） | ✅ | manifest 配置 workdir |

### P0-B Agent 状态栏（§2.6）
| 任务 | 状态 | 说明 |
|---|---|---|
| `<agent_status>` 块自动注入 system 尾部 | ✅ | 步数/预算余量/工具调用计数/当前时间 |
| 工具调用计数器（从消息历史统计，工具名: N calls） | ✅ | 如 `phone_call: 3/3 ✗` |
| 每步更新（组装时动态生成；含 steps/run_id/profile/depth/revisions/时间） | ✅ | 零模型调用成本 |

### P0-C Pass^k 评估命令（§7.2.2/7.4）
| 任务 | 状态 | 说明 |
|---|---|---|
| `agent-kit eval` CLI 子命令 | ✅ | 批量跑任务集，统计 Pass@k/Pass^k |
| 任务集 JSON 格式（input/expect/profile） | ✅ | 对齐书中四要素 |
| 验证器（contains / exact / judge:LLM-as-judge） | ✅ | Evaluator 槽位扩展 |
| 统计输出（Pass@k / Pass^k / 平均步数） | ✅ | 接 LlmUsage 事件 |

### P1-D Skills 渐进披露（§2.5）
| 任务 | 状态 | 说明 |
|---|---|---|
| AGENT_KIT_SKILLS_DIR 目录扫描（递归发现 SKILL.md） | ✅ | `[{path: "skills/deploy/SKILL.md"}]` |
| SKILL.md frontmatter 解析（name + description） | ✅ | 元数据常驻上下文 |
| `skill_load` 内置工具 | ✅ | 命中时加载正文，作为 user message 注入 |
| 目录自动生成（常驻 system 注入） | ✅ | 按 description 路由 |

### P1-E 工具索引模式（§4.4）
| 任务 | 状态 | 说明 |
|---|---|---|
| 工具数超阈值(20)自动切换索引模式 + layered 装配 + EchoSummarizer | ✅ | 只暴露 name+one-line desc |
| `tool_detail` 内置工具（按名取完整 schema+未知名候选） | ✅ | 模型"搜索→查看→调用" |
| Cursor 实测 token 减少 46.9% | ⬜ | 基准验证 |

### P1-F 分层压缩管线（§2.7.4）
| 任务 | 状态 | 说明 |
|---|---|---|
| 第 2 层：噪声直接删除（低价值不摘要直接删） | ✅ | `defaults/context.rs` 层 2 已实现 |
| 第 4 层：归档式逐轮摘要（git-log 式保留脉络） | ✅ | 窗口丢弃段提炼每轮「目标 → 结论」脉络行入 notes（`archived_rounds_digest`），原文仍溢盘可取回；无 user 边界时跳过 |
| 第 5 层：LLM 全量压缩（带熔断器） | ✅ | `context.summarizer = "llm"` 装配 LlmSummarizer（调用计入 LlmUsage 事件与 metrics）；连续失败熔断跳过摘要层 |
| 任务相关性策略（CompressionMode 按 profile 调整预算加成） | ✅ | breadth/depth/inspiration |

### P1-G team_note 乐观锁 + delegate 验证（§10.5）
| 任务 | 状态 | 说明 |
|---|---|---|
| team_note 乐观锁（版本号 + run_id + CAS 冲突拒绝 + head_version 暴露） | ✅ | 乐观锁 |
| delegate 结果可选验证步骤 | ✅ | `delegate {verify:{profile,expect}}`：PASS 协议复核（同步/异步子运行），见 run_loop.rs |

### P2-H 经验沉淀闭环（§9.2）
| 任务 | 状态 | 说明 |
|---|---|---|
| run 结束自评（should_memorialize + experience_text） | ✅ | 有价值经验打 experience 标签 |
| 经验自动沉淀到会话（experience 标签） | ✅ | "睡眠学习"最小实现 |

### P2-I 失败归因 CLI（§7.5.2）
| 任务 | 状态 | 说明 |
|---|---|---|
| `agent-kit attribute --run <id>` 回放轨迹 | ✅ | 从 SQLite events 读取 |
| 首个偏离步骤定位（工具错误/运行失败） | ✅ | 需求理解/工具误用/参数错误/提前终止 |

### P2-J 混合检索（§3.2.4）
| 任务 | 状态 | 说明 |
|---|---|---|
| BM25 稀疏检索（替代 TF-IDF 打分） | ✅ | Okapi BM25（k1=1.2, b=0.75）与 TF-IDF 余弦并行打分 |
| RRF（Reciprocal Rank Fusion）融合排序 | ✅ | k=60 名次融合（缺席路文档只计单路贡献） |
| 稠密检索扩展接口（`Embedder` + 索引 + `kb_add/kb_search`，Python 参考） | ✅ | 内核 RAG 保持词法混合检索；语义检索经 tools 槽位接入 |
| 内置 embeddings API 调用 | ⬜ | 需确定网络/凭证/维度迁移策略后再做 |

---

## Phase 1 · MVP → 试用（解除进入门槛）

### P1-1 真实模型适配器
| 任务 | 语言 | 状态 |
|---|---|---|
| OpenAI 兼容 adapter | Python | ✅ 零依赖 |
| OpenAI 兼容 adapter | Java | ✅ |
| OpenAI 兼容 adapter | TypeScript | ✅ |
| Anthropic adapter | Python（原生 Messages API） | ✅ |
| Gemini adapter | Python（原生 generateContent） | ✅ |
| Anthropic/Gemini | TypeScript / Java | ⬜（可先用 OpenAI 兼容端点） |

### P1-2 MCP 客户端
| 任务 | 状态 |
|---|---|
| MCP stdio（握手+发现+注册） | ✅ |
| Coding 工具包（git_status/diff/commit + code_search, AGENT_KIT_CODING=on） | ✅ |
| 真实场景 e2e（HTTP LLM + RBAC 审批 + RAG + 文件落盘 + sqlite） | ✅ |
| GitHub Actions CI（Rust 双 feature + clippy + 3 SDK，Ubuntu 单平台） | ✅ | `.github/workflows/ci.yml`；多平台矩阵与真实场景 e2e 未做 |
| MCP Streamable HTTP（JSON/SSE 响应、`Mcp-Session-Id`、HTTPS + bearer token） | ✅ |

### P1-3 二进制分发
| 任务 | 状态 |
|---|---|
| Python wheel 内嵌二进制（setup.py） | ✅ |
| Maven jar 内嵌 | ⬜ |
| npm 平台包 | ⬜ |
| CI/CD 多平台构建 | 🔨 release.yml 已具备三平台二进制 + SBOM + cosign；尚无 tag/实际发布 |

### P1-4 基础 CLI
| 任务 | 状态 |
|---|---|
| inspect 骨架 | ✅ |
| eval 命令(Pass@k/Pass^k/tokens/judge) | ✅ | `core/src/eval_cli.rs`；装配对齐 run(required 失败/optional 降级+WARNING)；--approve/--state-dir/--json；纯内置清单见 manifest.eval.json；入口侧 SDK 评测三语言已落地 |
| attribute 命令(首错定位+配置提示) | ✅ | |

### P1-5 Docker
| 任务 | 状态 |
|---|---|
| Dockerfile | ✅ |
| docker-compose（含 PG+Prometheus+Grafana） | ✅ |

---

## Phase 2 · 试用 → 生产

### P2-1 可观测性
| 任务 | 状态 |
|---|---|
| Prometheus metrics | ✅ |
| 健康检查 | ✅ |
| /healthz 探活端点 + 指标绑定告警 / REQUIRED fail-closed | ✅ |
| 事件日志与检查点后端解耦（全后端可回放 + run_index 镜像 + 保留期） | ✅ |
| OpenTelemetry OTLP 导出（HTTP/JSON，GenAI 语义约定可见部分；内建 `otlp`） | ✅ |
| 成本聚合报表 | ⬜ |

### P2-2 持久化
| 任务 | 状态 |
|---|---|
| SQLite checkpointer | ✅ |
| blob GC 周期回收（journal + TTL 全后端接线 + 空日志保护） | ✅ |
| PostgreSQL checkpointer | ✅ | 经 state_store **扩展示例**落地（`sdk-python/examples/pg_state_store.py`，JSONB 整值覆盖写；非内核内置，内核零 PG 依赖） |
| 检查点版本化 | ✅ | `state_version` 字段；高于引擎版本的检查点明确拒绝加载 |

### P2-3 可靠性
| 任务 | 状态 |
|---|---|
| LLM 重试+指数退避 | ✅ |
| 断路器 | ✅ |
| 熔断+降级链(fallback_to 插件链式降级) | ✅ |

### P2-4 安全
| 任务 | 状态 |
|---|---|
| 口令握手 | ✅ |
| RBAC | ✅ |
| TLS 传输 | ✅ | `AGENT_KIT_TLS_CERT/KEY`（rustls，控制 + 插件连接）+ `AGENT_KIT_TOKENS` 多令牌 |
| 插件沙箱 | 🔨 | `run_command` 与 git 命令已接 Sandbox::exec(local=超时/输出上限,deny=无 exec 工具);文件三件套/code_search 是 fs 操作(工作区路径约束),插件进程沙箱化在路线图 |
| TLS 插件多路复用 | ✅ | Unix：split I/O driver 已生产化接入 `PluginConn`（双在途重叠测试）；心跳 ping/pong + SDK 断线重连（内核原地 rebind）；非 Unix TLS 退回串行/跨平台 poll 仍在路线图 |
| 审计日志持久化 | ✅ | `AGENT_KIT_AUDIT_LOG` JSONL + 大小滚动；治理事件白名单 |

---

## Phase 3 · 生产 → 规模化

| 任务 | 状态 |
|---|---|
| 多实例水平扩展 | ⬜ |
| 多租户隔离与计费 | ⬜ |
| K8s Operator / Helm | ⬜ |
| Web 监控面板 | ⬜ |
| 插件脚手架 CLI | ⬜ |
| 异步运行时迁移 | ⬜ |
