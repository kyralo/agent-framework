# Agent Kit 文档索引

> 系统化文档目录。按读者意图组织：入门 → 架构 → 按主题指南 → 参考 → 运维。
> 约定：代码是唯一事实来源；发现文档与代码不一致时以代码为准并修文档。

```
docs/
├── INDEX.md                      ← 你在这里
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
    └── runbook.md                  部署/监控/健康检查/优雅关停/评估/故障排查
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

## 其他仓库级文档

| 文件 | 内容 |
|---|---|
| `README.md` | 项目门面(概览+快速链接) |
| `TODO_PLAN.md` | 工业落地路线图(Phase 0-3 + 已完成基线) |
| `QUICKSTART.md` / `INTEGRATION.md` | 根目录便捷副本(内容同 docs/,以 docs/ 为准) |
| `agent-kit-design.html` | 设计要点可视化(决策/架构/四范式/性能/路线) |
| `agent-kit-flows.html` | 10 个用户流程图 |
| `agent-kit-bench-report.html` | 性能基准报告(数字以 benchmarks.md 为准) |
| `agent-kit-insights.html` | 《深入理解 AI Agent》28 项要点对照 |

## 文档维护约定

1. 新功能落地时,同步更新对应 guide + configuration(如涉及配置)+ INDEX(如新增文件)
2. 基准数字只写在 [benchmarks.md](reference/benchmarks.md),别处引用不复写
3. 每份 guide 头部标注源码位置,读者可直达代码验证
4. 根目录 md 是副本,docs/ 是正本;冲突以 docs/ 为准
