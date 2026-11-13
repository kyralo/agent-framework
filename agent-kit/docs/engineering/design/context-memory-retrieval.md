# 上下文 / 记忆 / 检索设计

> 代码：`defaults/context.rs`（550 行）、`engine/memory/`、`engine/retrieval.rs`（601 行）、`engine/experience.rs`。
> 使用指南：[context-engineering](../../guides/context-engineering.md)、[memory-and-rag](../../guides/memory-and-rag.md)。本文讲机制与参数。

## 上下文组装（defaults/context.rs）

三个内置实现（context 槽位 `builtin` 选择）：

### budget（默认）——两级压缩

每次组装传入预算 `limits.context_budget`（缺省 24000 字符）：

1. **第一级**：超预算时从最旧的工具结果开始截断（`MSG_OVERHEAD=16`、`TRIM_MIN=64` 下限），压缩点插入 `COMPRESSED_MARK`（`"[COMPRESSED]"`）标记——模型知道此处被裁剪。
2. **第二级**：仍超则丢弃最旧的完整消息（发 `ContextCompressed {trimmed_tool_results, dropped_messages}` 事件）。

### layered——任务感知 + LLM 摘要

- 在 budget 之上叠加分层视图（`TaskAwareAssembler`）：按当前任务相关性组织历史。
- **LlmSummarizer**（`summarizer = "llm"` 时启用）：把被裁掉的旧轮次交给当前模型层做摘要，`MAX_SUMMARY_CHARS = 800` 封顶；摘要以 `[COMPRESSED] <note> <summary>` 形式插回 system 位。摘要调用计入 `LlmUsage` 事件与 metrics。
- echo 内置模型下摘要无压缩价值（echo 原样返回），接真实模型层后才生效——文档如实声明。

### simple——直通

不做压缩，适合超长预算或调试。

## 会话内检索（retrieval.rs，RAG）

`AGENT_KIT_RAG=on` 启用后注册 `retrieval_add` / `retrieval_search` 内置工具；sqlite 持久化（`AGENT_KIT_STATE_DIR` 下）：

- **分块**：`chunk_text` 按句子边界切（中文标点 `。！？；` 与英文 `!?;` 同等对待），`MAX_CHUNK=500` / `MIN_CHUNK=200`，短块向后合并（不超过 MAX_CHUNK）。
- **打分**：TF 向量 + 余弦相似度（无外部 embedding 依赖），阈值 0.01，按分排序取 top-k——参数名 `top_k`，缺省 5、上限 20。
- 结果带 source 与分数返回给模型。

## 用户记忆（engine/memory/，`AGENT_KIT_MEMORY=on`）

- **HybridMemoryStore**（sqlite，`AGENT_KIT_STATE_DIR` 目录）：四格式记录（`simple(key,value)` / `enhanced(text,tags)` / `json_card(path,value)` / `advanced(category,data,backstory,person,relationship)`），检索支持按 person / relationship / tag 过滤 + 文本匹配。
- **槽位优先级**：memory 槽位扩展已连接时，`memory_write/read` 工具绑定到槽位实现，`AGENT_KIT_MEMORY` 混合存储被忽略（装配日志声明）；未连接且 env 开启时用 HybridMemoryStore。
- **记忆 Hook**：`on_memory_write`（source=model/engine，可拦截）、`on_memory_read`（可过滤结果）经 hooks 槽位生效。

## 经验沉淀（experience.rs）

`should_memorialize(state)` 判断是否值得沉淀：**Finished 且路径非平凡**（步数 > 1 或用过工具——一步直达没有经验价值）；满足则 `experience_text` 生成条目（EnhancedNote 格式，`tags: ["experience"]`）存入记忆系统——下次 recall 注入上下文。中文输入不 panic（测试锚定）。

## 与预算的联动

工具结果超过 `limits.result_ref_bytes`（缺省 64 KiB）→ `blobs.spill()` 溢盘为 `ResultRef`，历史里只留摘要（`summary_text`），模型经 `read_reference` 按需读全文——先溢盘、后压缩，两级配合（详见 [state-observability-runtime](state-observability-runtime.md)）。
