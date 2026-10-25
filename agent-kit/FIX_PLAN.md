# 功能修复计划

> 依据六轮排查(死码扫描→行为验证→配置可达性→集成链路→中文链路→设计审查)的累计发现制定。
> 优先级:P0 = 修复断链/防事故(立即)→ P1 = 补齐半成品(本周)→ P2 = 设计债(排期)。

---

## P0 · 立即修复(断链与事故预防)

### P0-A `tool_detail` 工具(§4.4 索引模式断链)
| 项 | 说明 |
|---|---|
| 问题 | 工具索引模式已实现(>20 个工具时 schema 置空+提示"use tool_detail"),但 **tool_detail 工具本身不存在**——索引模式下模型拿不到完整参数定义,工具调用必然失败。又一处"半边实现" |
| 方案 | 内置 `tool_detail(name)` 工具:从 ToolRegistry 返回完整 ToolSpec JSON |
| 工作量 | 0.5 天(含测试) |

### P0-B BlobStore 引用计数清理
| 项 | 说明 |
|---|---|
| 问题 | 溢盘文件只增不减——长驻服务磁盘无限增长(200KB×百万次=200GB) |
| 方案 | spill 时引用计数+1;run 终态时扫历史中的引用 id 计数-1;归零删文件。简化版:进程启动时扫 sqlite/内存 runs 中全部活跃引用,删除孤儿文件 |
| 工作量 | 1 天 |

### P0-C team_note 条数上限
| 项 | 说明 |
|---|---|
| 问题 | notes 数组无独立上限——持续追加直到顶满 64KB scratch 上限才报错(错误信息是"team board full",模型不知道已写了多少条) |
| 方案 | 上限 100 条(可配置);达到上限时返回当前条数提示模型先 `team_note_read` 再决定覆写 |
| 工作量 | 0.5 天 |

### P0-D eval 支持 LLM-as-judge
| 项 | 说明 |
|---|---|
| 问题 | eval 只有 contains/exact——开放式任务(写作/代码生成)无法自动判分,书 §7.5.1 的核心方法论不可用 |
| 方案 | expect 支持 `judge: <评判标准>` 前缀——eval CLI 经管线调插件模型按标准打 PASS/FAIL |
| 工作量 | 1 天 |

## P1 · 本周补齐(半成品完成)

### P1-E inspect 实做
| 项 | 说明 |
|---|---|
| 问题 | CLI inspect 是骨架(打印占位提示)——文档声称"查看运行树/事件回放"不成立 |
| 方案 | sqlite 后端下:`--session <id>` 调 `list_runs` 列运行树;`--run <id>` 调 `load_events` 回放(与 attribute 共用数据源) |
| 工作量 | 1 天 |

### P1-F LLM 降级链
| 项 | 说明 |
|---|---|
| 问题 | RemoteLlm 的 fallback 只有一层(builtin echo)——真实场景需要 OpenAI→Anthropic→本地的多层降级 |
| 方案 | manifest `llm.fallback_chain: [plugin-a, plugin-b]`——断路器打开后按序尝试;全部失败才到 builtin |
| 工作量 | 1.5 天 |

### P1-G 非 sqlite 后端的 attribute 提示
| 项 | 说明 |
|---|---|
| 问题 | file/in_memory 后端下 `attribute` 报"no event database"——用户体验差但至少有提示;改为自动建议切换 sqlite |
| 方案 | 错误信息附 manifest 配置示例 |
| 工作量 | 0.5 小时 |

## P2 · 排期(设计债,非紧急)

| 项 | 问题 | 建议 |
|---|---|---|
| 压缩层序差异化 | CompressionMode 只调预算倍数,书中"检索保广度/分析保深度/创作保灵感"的层序差异未做 | 等真实压缩场景出现再做 |
| delegate 完成验证 | 子运行"声称完成≠完成"——需父运行或第三方验证 | 需设计验证协议 |
| BM25+embedding 混合检索 | TF-IDF 已可用;稠密检索需接 embedding API | 等真实检索质量反馈 |
| 归档式逐轮摘要 | LayeredAssembler 层 C 是整体替换;git-log 式逐轮独立记录未做 | 长会话场景出现再做 |
| 插件沙箱 | 第三方插件可读写任意文件 | 接 MCP 生态前必须做 |
| TLS | 明文 TCP 仅限本机回环 | 跨机部署前必须做 |
| PostgreSQL | sqlite 单进程;多实例需共享存储 | 水平扩展前必须做 |

## 连续验证机制(防"修复的假完成")

六轮排查的最大教训:**replace 静默失败 + grep 粗匹配验证 = 假修复**(TS status 两轮才真修好)。所有后续修复必须:

1. 补丁写入后 `assert` 命中(不命中即报错,不允许静默跳过)
2. 修复后编译+测试+e2e 三重显式验证
3. 跨语言修复必须三语言各自编译验证(不允许"Python 过了就当全过")
4. 中文场景测试纳入常规回归(六轮发现 3 个中文失效)

---

## 进度追踪

| 项 | 状态 | 完成时间 |
|---|---|---|
| P0-A tool_detail | ✅ | 快照方案+未知名候选提示+2 测试(索引模式配套闭环) |
| P0-B BlobStore 清理 | ✅ | cleanup_orphans+refs_in_state(启动回收孤儿) |
| P0-C team_note 上限 | ✅ | 100 条,满时提示 read+restructure |
| P0-D LLM-as-judge | ✅ | judge: 前缀经插件模型 PASS/FAIL(严格口径) |
| P1-E inspect 实做 | ✅ | --session 列运行树/--run 详情+事件回放 |
| P1-F 降级链 | ✅ | fallback_to 链式降级(插件级,builtin 兜底);链节点免占槽握手 | |
| P1-G attribute 提示 | ✅ | 附 sqlite 配置示例 |
