use crate::contracts::model::{CallCtx, Message};

/// 一次组装的结果：发给模型的消息，加上压缩报告（用于事件与观测）。
pub struct Assembled {
    pub messages: Vec<Message>,
    /// 被截断为占位符的旧工具结果条数。
    pub trimmed_tool_results: usize,
    /// 被滚动窗口丢弃的最旧消息条数。
    pub dropped_messages: usize,
    /// 被滚动窗口丢弃的消息原文（引擎负责溢盘为引用，压缩点不丢信息）。
    pub dropped: Vec<Message>,
    /// 被噪声删除直接移除的低价值工具结果条数（§2.7.4 第 2 层）。
    pub pruned_noise: usize,
    /// 被上下文感知 LLM 摘要替换的轮次数（§2.7.4 第 4 层）。
    pub summarized: usize,
}

impl Assembled {
    pub fn passthrough(messages: Vec<Message>) -> Self {
        Assembled { messages, trimmed_tool_results: 0, dropped_messages: 0, dropped: vec![], pruned_noise: 0, summarized: 0 }
    }

    pub fn compressed(&self) -> bool {
        self.trimmed_tool_results > 0 || self.dropped_messages > 0 || self.pruned_noise > 0 || self.summarized > 0
    }
}

/// LLM 摘要器：分层压缩的"上下文感知摘要"层用它蒸馏原始记录（§2.7.4 第 4 层）。
/// 实现应把查询意图（当前任务）与已有信息纳入压缩决策——
/// 书中实验：上下文感知压缩比无压缩节省 76% token（40,157 vs 166,043）。
pub trait Summarizer: Send + Sync {
    /// `query` 是当前任务目标；`content` 是待压缩的原始文本（通常是旧轮次的拼接）。
    /// 返回结构化摘要（建议格式："目前已知：A…，B…，还缺 C"）。
    fn summarize(&self, query: &str, content: &str) -> crate::error::Result<String>;
}

/// 上下文工程：把系统提示、记忆笔记、历史组装成发给模型的消息。
///
/// `budget_chars` 是本次调用的字符预算（约 4 字符 ≈ 1 token；`usize::MAX` 表示不限）。
/// 实现应按分层管线处理（§2.7.4）：
/// 溢盘/截断旧工具结果 → 噪声直接删除 → 上下文感知 LLM 摘要 → 滚动窗口。
///
/// 并保持前缀稳定（system 与较早的消息不改写，压缩只发生在边界处）以利用提示缓存。
pub trait ContextAssembler: Send + Sync {
    /// # Errors
    /// 组装失败（内置实现不会失败；管线扩展按槽位语义决定 fail-open 回退或
    /// fail-closed 上抛——`required` 扩展的传输失败必须上抛，否则强语义形同虚设）。
    fn assemble(
        &self,
        system: Option<&str>,
        history: &[Message],
        memory_notes: &[String],
        budget_chars: usize,
    ) -> crate::error::Result<Assembled>;

    /// 带运行上下文（run_id/trace_id）的组装。默认忽略上下文，调用 [`assemble`]。
    /// 远端增量历史用它按 run 维护基准线；内置实现无需覆盖。
    fn assemble_with_ctx(
        &self,
        _ctx: &CallCtx,
        system: Option<&str>,
        history: &[Message],
        memory_notes: &[String],
        budget_chars: usize,
    ) -> crate::error::Result<Assembled> {
        self.assemble(system, history, memory_notes, budget_chars)
    }
}

/// 组装上下文：带任务目标的完整参数（上下文感知压缩需要知道"为什么压缩"）。
pub trait TaskAwareAssembler: Send + Sync {
    fn assemble_for_task(
        &self,
        system: Option<&str>,
        history: &[Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: &str,
    ) -> crate::error::Result<Assembled>;

    /// 带运行上下文的版本；默认转调 [`assemble_for_task`]。
    fn assemble_for_task_with_ctx(
        &self,
        _ctx: &CallCtx,
        system: Option<&str>,
        history: &[Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: &str,
    ) -> crate::error::Result<Assembled> {
        self.assemble_for_task(system, history, memory_notes, budget_chars, task_query)
    }
}
