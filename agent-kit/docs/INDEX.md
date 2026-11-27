# Agent Kit 文档索引

> 系统化文档目录。按读者意图组织：入门 → 架构 → 按主题指南 → 参考 → 运维。
> 约定：代码是唯一事实来源；发现文档与代码不一致时以代码为准并修文档。
>
> **阅读路线**：`product/`（要不要用）→ `getting-started/`（怎么跑）→ `guides/`（怎么用）→
> `engineering/`（怎么实现，权威代码设计）→ `reference/`（精确契约）→ `operations/`（怎么运维）。
> `planning/` 记录设计意图与路线；`process/` 记录评估与修复历史（过程文档，与工程文档分开）。
> `architecture/` 偏分层叙事与多 Agent 方案评估，与 `engineering/` 互补。

```
docs/
├── INDEX.md                      ← 你在这里
├── product/                      产品文档（价值与能力全景，面向决策者/产品）
│   ├── product-overview.md         定位/解决的问题/目标用户/设计原则/边界
│   └── feature-matrix.md           功能清单×状态×入口×文档链接
├── planning/                     策划文档（设计意图与演进，面向架构评审）
│   ├── design-decisions.md         关键设计决策 ADR 摘要（12 条）
│   └── roadmap.md                  已落地/近期/中期/远期/明确不做
├── engineering/                  工程文档（代码设计，面向维护者）
│   ├── code-architecture.md        代码架构总览（系统架构图+模块地图+装配流）
│   ├── design/                     按模块的设计详述
│   │   ├── run-loop.md               运行循环/预算树/取消/挂起（含状态机图）
│   │   ├── registry-manifest.md      清单校验/槽位/装配/失败语义
│   │   ├── pipeline-protocol.md      帧层/多路复用/增量历史/槽位代理
│   │   ├── collaboration.md          异步委派/组合取消/黑板与收件箱
│   │   ├── tools-and-sandbox.md      工具注册/文件/coding/MCP/沙箱边界
│   │   ├── context-memory-retrieval.md 上下文/记忆/RAG 设计
│   │   ├── typed-channels.md         typed channels（schema/合并语义）
│   │   ├── state-observability-runtime.md 状态/可观测/运行时
│   │   ├── eval-system.md            评测三层一语义（含数据流图）
│   │   └── sdk-design.md             三语言 SDK 分层与 parity
│   ├── testing-strategy.md         测试矩阵/文档契约/变异验证/确定性手段
│   ├── ci-cd.md                    CI 步骤与本地对齐命令
│   └── diagrams/                   架构图（archify 规格+SVG+交互 HTML）
├── process/                      过程文档（评估与修复记录，与工程文档分开）
│   ├── audit-log.md                评估→修复时间线（R0-R24）与基线演进
│   └── known-limitations.md        已知限制与未决项（影响/缓解/去向）
├── getting-started/              入门
│   ├── quickstart.md               5 分钟跑通第一个 Agent
│   └── integration.md              接入文档(四条路径/内置能力/配置/FAQ)
├── architecture/                 架构
│   ├── architecture.md             分层与进程模型(机制 vs 策略)
│   ├── multi-agent.md              多 Agent 协作:原语/方案评估/路线图
│   ├── engine-internals.md         引擎内部机制(模块地图逐个说明)
│   └── diagrams/                   架构图 SVG
│       ├── architecture.svg          四层架构
│       ├── loops.svg                 三层循环状态机
│       ├── paradigms.svg             四范式×引擎机制映射
│       └── review-gate.svg           评审门流程
├── guides/                       按主题深度指南
│   ├── context-engineering.md      上下文工程(组装/状态栏/分层压缩/溢盘/增量/缓存)
│   ├── hooks-guide.md               Hook 拦截器(六类挂点/fail 语义/前缀契约)
│   ├── security-rbac.md            安全与权限(角色表/裁决/审批/沙箱)
│   ├── tool-development.md         工具开发(契约/治理/内置全景/MCP/Skills/四范式)
│   ├── memory-and-rag.md           记忆与知识库(四格式/RAG/经验沉淀)
│   └── sdk-development.md          SDK 开发(三语言对等/SPI/适配器)
├── reference/                    参考
│   ├── protocol.md                 管线协议 v1(帧/握手/能力协商/方法)
│   ├── interfaces.md               契约与接口汇总(trait/内置实现/降级)
│   ├── configuration.md            manifest + 环境变量完整参考
│   └── benchmarks.md               性能基准(12 维度实测,唯一权威来源)
└── operations/                   运维
    ├── runbook.md                  部署/监控/健康检查/优雅关停/评估/故障排查
    └── real-model-validation.md    真实 Provider 烟测（ops/coding + 任务集 + gap log）
```

## 按读者意图导航

**我是新用户,想快速试一下** → [quickstart](getting-started/quickstart.md) → 卡住了看 [integration FAQ](getting-started/integration.md#8-常见问题)

**我要把它接进我的项目** → [integration](getting-started/integration.md) → 细节按主题进 guides

**我想理解它为什么这样设计** → [architecture](architecture/architecture.md) → [engine-internals](architecture/engine-internals.md)

**我要写工具/接模型/加记忆** → [tool-development](guides/tool-development.md) / [sdk-development](guides/sdk-development.md) / [memory-and-rag](guides/memory-and-rag.md)

**我要调优上下文与成本** → [context-engineering](guides/context-engineering.md) → [benchmarks](reference/benchmarks.md)

**我在配置权限/审批** → [security-rbac](guides/security-rbac.md) → [configuration](reference/configuration.md)

**我在部署与排障** → [runbook](operations/runbook.md)

**我要实现协议/扩展 SDK 到新语言** → [protocol](reference/protocol.md) → [interfaces](reference/interfaces.md)

**我在评估要不要采用** → [产品概览](product/product-overview.md) → [功能清单](product/feature-matrix.md)

**我想知道为什么这样设计** → [设计决策](planning/design-decisions.md) → [路线图](planning/roadmap.md)

**我要维护/修改内核代码** → [代码架构](engineering/code-architecture.md) → [design/](engineering/design/run-loop.md)（10 篇模块设计）→ [测试策略](engineering/testing-strategy.md) → [CI](engineering/ci-cd.md)

**我想了解项目的评估修复历史/当前限制** → [过程记录](process/audit-log.md) → [已知限制](process/known-limitations.md)

## 其他仓库级文档

| 文件 | 内容 |
|---|---|
| `README.md` | 项目门面(概览+快速链接) |
| `TODO_PLAN.md` | 工业落地路线图(Phase 0-3 + 已完成基线) |
| [pg-state-store](guides/pg-state-store.md) | PostgreSQL StateStore 扩展示例（外挂数据库） |
| `QUICKSTART.md` / `INTEGRATION.md` | 根目录便捷副本(内容同 docs/,以 docs/ 为准) |
| `agent-kit-design.html` | 设计要点可视化（历史快照；实现与数字以 docs/ 为准） |
| `agent-kit-bench-report.html` | 性能基准报告（历史快照；数字以 benchmarks.md 为准） |
| `agent-kit-insights.html` | 《深入理解 AI Agent》28 项要点对照（历史快照） |

## 文档维护约定

1. 新功能落地时,同步更新对应 guide + configuration(如涉及配置)+ INDEX(如新增文件)
2. 基准数字只写在 [benchmarks.md](reference/benchmarks.md),别处引用不复写
3. 每份 guide 头部标注源码位置,读者可直达代码验证
4. 根目录 md 是副本,docs/ 是正本;冲突以 docs/ 为准
