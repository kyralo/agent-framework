# 记忆与知识库指南

> 跨会话的持久化知识。本文按写入与检索两条代码路径讲透四格式记忆、实体消歧、RAG 与经验沉淀。
>
> 源码锚点:`core/src/engine/memory/{record,store,tools}.rs`、`retrieval.rs`、`experience.rs`。

## 四种格式:为什么是四种,各自何时用

同一条信息可用不同粒度表示——粒度与结构复杂度递进,各自命中一类场景:

| 格式 | 构造器 | content 结构 | 适用 | 代价 |
|---|---|---|---|---|
| SimpleNote | `simple(key, value)` | `{"key","value"}` | 大量非关键事实(邮箱/偏好) | 关联性丢失 |
| EnhancedNote | `enhanced(text, tags)` | `{"text"}` | 叙事完整(工作经历/事件) | 冗余、更新难 |
| JsonCard | `json_card("work.position.title", v)` | 嵌套对象 | 可分类结构化(部分更新) | 刚性分类假设 |
| AdvancedCard | `advanced(category,data,backstory,person,rel)` | data+全元字段 | 关键少量(人物/健康) | 生成维护贵 |

生产是**混合模式**:模型经 `memory_write` 按信息特征选格式——关键少量走 Advanced(消歧),大量非关键走 Simple(O(1)),可分类走 JsonCard(路径更新),叙事走 Enhanced(全文)。

## 写入路径:memory_write 的完整执行

```
模型调用 memory_write {format:"advanced_card", data:{…}, person_name:"张三",
                       person_role:"心脏科医生", relationship:"father's cardiologist",
                       backstory:"帮父亲预约时提到"}
  │
  ▼
MemoryWriteTool.invoke(files 判定: side_effect=write → RBAC→审批后才到这里)
  ├─ 按 format 分派到对应构造器(record.rs):
  │    simple_note   → key/value 校验非空 → MemoryRecord::simple
  │    enhanced_note → text 非空 → enhanced(text, tags)
  │    json_card     → path 非空 → set_nested 递归建嵌套:
  │                     set_nested({}, ["work","position","title"], v)
  │                       → {"work":{"position":{"title":v}}}
  │                     顶层类别进 tags
  │    advanced_card → Person{name,role} + backstory + relationship 全保留
  │    其他          → error("unknown format")
  ├─ MemoryRecord{ id: new_id("mem"), created_at/updated_at: now, confidence: 1.0, …}
  ▼
HybridMemoryStore.store(store.rs):
  ├─ INSERT … ON CONFLICT(id) DO UPDATE(同 id 重写=更新)
  ├─ simple_note 额外维护内存索引:simple_index[key] = id   ← O(1) 读的地基
  └─ SQLite WAL 事务(rebuild_simple_index 在启动时重建索引)
```

## 检索路径:四条正交的查法

```
memory_read {query? | person? | tag?, top_k}
  │
  ▼ MemoryReadTool.invoke 按参数路由:
  ├─ person → recall_by_person(person)
  │     recall(person, 20) 过滤 person.is_some() 且 name/role 包含
  │     ← 实体检索:找关于某人的所有 AdvancedCard
  ├─ tag    → recall_by_tag(tag):全文召回后按 tags 精确过滤
  └─ query  → recall(query, top_k):
        SELECT 全部 ORDER BY confidence DESC, updated_at DESC
        逐条:search_text() = content JSON + backstory + person.name/role
                          + relationship + tags 拼接 → 小写化
        分词匹配:query 按空白/中文标点切词,任一词命中 search_text 即匹配
          ← 为什么分词而非整段子串:"TechCorp 推荐系统" 应命中
            "用户在 TechCorp 担任…推荐系统…"(词各自命中即可)
        按 confidence 排序截断 top_k
```

### AdvancedCard 实体消歧(核心场景)

两个"张医生"共存时的裁决路径:

```json
{"doctor":"张三","specialty":"牙科"},     person:{name:"张三",role:"牙科医生"},
  relationship:"my dentist",             backstory:"2024-03 体检时提到"
{"doctor":"张三","specialty":"心脏科"},   person:{name:"张三",role:"心脏科医生"},
  relationship:"father's cardiologist",  backstory:"帮父亲预约时提到"
```

- `memory_read(query="my dentist")` → search_text 含 relationship → 只命中牙科条(测试断言 specialty=="牙科")
- `memory_read(query="心脏科")` → 只命中心脏科条且 relationship 可读
- `memory_read(person="张三")` → 两条都回(带 relationship 供上层区分)

消歧的三个字段各司其职:`backstory`="为什么"存(信息获取的叙事上下文);`person`="关于谁"(实体模型);`relationship`="与用户的关系"(多身份场景的钥匙——用户可为多个家庭成员各维护一套关系网)。

## 更新与遗忘

- JsonCard 路径更新:`update_json_card(id, "work.position.title", v)` —— `set_nested` 递归写入,不影响兄弟键(work.company.name 不动)
- 遗忘:`forget(id)` 单条;`forget_tag(tag)` 按标签批量(SQL LIKE 匹配 tags JSON 数组)
- confidence 字段:模型推断的记忆可标低置信,检索排序天然靠后(当前默认 1.0,字段与排序已就绪)

## RAG 检索路径(`AGENT_KIT_RAG=on`)

```
retrieval_add(content, source)                    写(需审批)
  ├─ chunk_text:按段落分块(≤500 字符;超长段按句子再切;短段合并)
  └─ 逐块:INSERT documents → last_insert_id → TF 向量化(词频/总数)
            → 逐词 INSERT terms(doc_id, term, tf)

retrieval_search(query, top_k)                    读
  ├─ query TF 向量化 → query_tfidf = tf × ln(1 + N/(1+df[term]))    ← IDF 用全局文档频率
  ├─ SQL 取包含任一 query 词的候选文档(IN 子句 + GROUP BY doc_id)
  ├─ 逐候选:读全向量 terms → doc_tfidf(同公式) → cosine(query_tfidf, doc_tfidf)
  │            = Σ(q·d) / (|q|·|d|),任一为零直接 0
  └─ score>0.01 过滤 → 按分数降序 → top_k → "[i] (score=0.87, source=rust-intro)\n正文"
```

**智能体化 RAG**(§3.3.4):检索是工具而非前置管道——模型"思考→行动(搜)→观察(不够?)→换词再搜→交叉验证→作答",这个循环由 ReAct 状态机天然承载,零额外机制。

## 经验沉淀闭环(`experience.rs`,§9.2 知识通道)

run 结束时的自动评估,插在 run_loop 的 Finished 分支:

```rust
if should_memorialize(state) {                       // 条件:status==Finished
    let text = experience_text(state);               //   && (steps>1 || 用过工具)
    rt.state.scratch_put(session, "experience:{run_id}",  // 一步直达的没有经验价值
        {"text": "Task '{input}' completed in {steps} steps
          using tools: {file_read×2, delegate×1}. Answer: {answer预览}",
         "tags": ["experience"]});
}
```

下次同类任务:模型调 `memory_read(tag="experience", query=…)` 检索过往经验注入决策——书中"睡眠学习"的最小实现(知识通道半自动闭环)。

## 持续进化四通道(§9.2):能力性质决定更新位置

| 通道 | 承载 | 本项目对应 | 状态 |
|---|---|---|---|
| 知识 | 事实、经验、例外 | memory(experience 标签) | ✅ |
| 指令 | 可语言化的策略 | Prompt/Skill | ✅ |
| 程序 | 确定性流程与约束 | 工具槽位 | ✅ |
| 参数 | 高维感知与隐式策略 | 模型后训练 | 超出引擎范围 |

四者互补非阶梯——医疗 Agent:参数识别病灶+知识库给最新指南+代码算风险指标。首要判断永远是:该能力能否被事实、语言规则或程序完整表达?
