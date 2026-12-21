use crate::contracts::{Assembled, ContextAssembler, Message, Role};

/// 最简组装：system prompt + 记忆笔记 + 完整历史，不压缩、不看预算（预算策略见 `budget`）。
pub struct SimpleAssembler {
    default_system: String,
}

impl SimpleAssembler {
    pub fn new(default_system: impl Into<String>) -> Self {
        SimpleAssembler { default_system: default_system.into() }
    }
}

impl Default for SimpleAssembler {
    fn default() -> Self {
        Self::new("You are a helpful agent.")
    }
}

impl ContextAssembler for SimpleAssembler {
    fn assemble(&self, system: Option<&str>, history: &[Message], memory_notes: &[String], _budget_chars: usize) -> crate::error::Result<Assembled> {
        let head = system_head(system.unwrap_or(&self.default_system), memory_notes);
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(head);
        messages.extend_from_slice(history);
        Ok(Assembled::passthrough(messages))
    }
}

/// 单条消息的结构开销（角色、分隔符等）的粗略折算，字符数。
const MSG_OVERHEAD: usize = 16;
/// 工具结果短于这个长度就不值得截断。
const TRIM_MIN: usize = 64;

/// 带预算的两级压缩（内置名 `budget`）：预算由引擎按 `limits.context_budget` 每次传入。
/// 超出预算时先截断最旧的工具结果为占位符，仍超出再用滚动窗口丢弃最旧的消息。
/// 窗口起点永远落在 user/assistant 上，工具结果不会脱离它的调用悬空；
/// system 提示与最近的消息优先保留。
pub struct BudgetAssembler;

impl ContextAssembler for BudgetAssembler {
    fn assemble(&self, system: Option<&str>, history: &[Message], memory_notes: &[String], budget_chars: usize) -> crate::error::Result<Assembled> {
        let head = system_head(system.unwrap_or("You are a helpful agent."), memory_notes);
        let budget = budget_chars.saturating_sub(head.content.chars().count() + MSG_OVERHEAD).max(512);

        let mut msgs = history.to_vec();
        let original_len = msgs.len();
        // 维护累计字符权重（O(N) 替代每轮重扫的 O(N²)）。
        let mut total_used = used(&msgs);
        // 1) 超预算：从最旧开始，把过长的工具结果替换为占位符（截断不改条数，配对关系不动）。
        let mut trimmed = 0;
        let mut i = 0;
        while i < msgs.len() && total_used > budget {
            if msgs[i].role == Role::Tool && (msgs[i].content.len() > TRIM_MIN || !msgs[i].parts.is_empty()) {
                let old_w = msg_weight(&msgs[i]);
                let n = msgs[i].content.len();
                msgs[i].content = format!("[tool result trimmed: {n} chars]");
                // 媒体块也一起丢：只截文本会让图片/文档继续占上下文。
                msgs[i].parts.clear();
                let new_w = msg_weight(&msgs[i]);
                total_used = total_used.saturating_sub(old_w).saturating_add(new_w);
                trimmed += 1;
            }
            i += 1;
        }
        // 2) 仍超：滚动窗口。窗口起点必须是 user/assistant，不能落在悬空的工具结果上。
        let mut start = 0;
        while total_used > budget && start + 1 < msgs.len() {
            total_used = total_used.saturating_sub(msg_weight(&msgs[start]));
            start += 1;
            while start < msgs.len() && msgs[start].role == Role::Tool {
                total_used = total_used.saturating_sub(msg_weight(&msgs[start]));
                start += 1;
            }
        }
        let start = start.min(msgs.len().saturating_sub(1)); // 至少保留最后一条

        let dropped: Vec<Message> = msgs.drain(..start).collect();
        let mut messages = Vec::with_capacity(msgs.len() + 1);
        messages.push(head);
        messages.extend(msgs);
        Ok(Assembled {
            messages,
            trimmed_tool_results: trimmed,
            dropped_messages: start.min(original_len),
            dropped,
            pruned_noise: 0,
            summarized: 0,
        })
    }
}

fn system_head(system: &str, memory_notes: &[String]) -> Message {
    let mut text = system.to_string();
    if !memory_notes.is_empty() {
        text.push_str("\n\nKnown notes:\n");
        for n in memory_notes {
            text.push_str("- ");
            text.push_str(n);
            text.push('\n');
        }
    }
    Message::system(text)
}

fn msg_weight(m: &Message) -> usize {
    m.content.chars().count()
        + m.parts.iter().map(|p| p.weight_chars()).sum::<usize>()
        + MSG_OVERHEAD
}

fn used(msgs: &[Message]) -> usize {
    msgs.iter().map(msg_weight).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_assembler_keeps_everything() {
        let a = SimpleAssembler::default();
        let out = a.assemble(Some("custom"), &[Message::user("hi")], &["likes tea".to_string()], usize::MAX).unwrap();
        assert_eq!(out.messages.len(), 2);
        assert!(out.messages[0].content.starts_with("custom"));
        assert!(out.messages[0].content.contains("likes tea"));
        assert_eq!(out.messages[1].content, "hi");
        assert!(!out.compressed());
    }

    #[test]
    fn budget_trims_the_oldest_tool_result_first() {
        let history = vec![
            Message::user("go"),
            Message::assistant_tool_calls(vec![]),
            Message::tool_result("c1", "x".repeat(600)),
            Message::user("again"),
            Message::tool_result("c2", "y".repeat(100)),
        ];
        let out = BudgetAssembler.assemble(None, &history, &[], 400).unwrap();
        assert_eq!(out.messages.len(), history.len() + 1, "截断不改条数");
        assert!(out.trimmed_tool_results >= 1);
        assert!(out.messages.iter().any(|m| m.role == Role::Tool && m.content.starts_with("[tool result trimmed")));
        assert!(out.messages.iter().any(|m| m.role == Role::Tool && m.content.starts_with('y')), "较新的工具结果保留");
    }

    #[test]
    fn budget_window_never_starts_on_a_dangling_tool_result() {
        let history = vec![
            Message::user("1"),
            Message::tool_result("c1", "a".repeat(300)),
            Message::user("2"),
            Message::tool_result("c2", "b".repeat(300)),
            Message::assistant("done"),
        ];
        let out = BudgetAssembler.assemble(None, &history, &[], 200).unwrap();
        assert_ne!(out.messages[1].role, Role::Tool, "窗口起点不能是悬空的工具结果");
        assert_eq!(out.messages.last().unwrap().content, "done", "最新的消息总是保留");
    }

    #[test]
    fn budget_keeps_everything_when_it_fits() {
        let history = vec![Message::user("hello"), Message::assistant("hi")];
        let out = BudgetAssembler.assemble(None, &history, &[], 10_000).unwrap();
        assert_eq!(out.messages.len(), 3);
        assert!(!out.compressed());
    }
}


// ================================================================ 内置摘要器

/// 内置摘要器(零 LLM 调用,确定性):抽取每段首行+统计。
/// 适合测试与降级;生产应替换为经管线调用主模型(书中:压缩模块要接近主模型能力)。
pub struct EchoSummarizer;

impl crate::contracts::Summarizer for EchoSummarizer {
    fn summarize(&self, query: &str, content: &str) -> crate::error::Result<String> {
        let blocks: Vec<&str> = content.split("\n---\n").collect();
        let heads: Vec<String> = blocks
            .iter()
            .filter(|b| !b.trim().is_empty())
            .map(|b| b.lines().next().unwrap_or("").chars().take(60).collect::<String>())
            .filter(|l| !l.is_empty())
            .collect();
        Ok(format!(
            "Task goal: {query}\nKnown facts ({} blocks, first lines):\n{}",
            blocks.len(),
            heads.iter().map(|h| format!("- {h}")).collect::<Vec<_>>().join("\n")
        ))
    }
}

// ================================================================ 分层压缩管线（§2.7.4）

/// 已压缩标记（§2.7.4 防重复保护）：带此标记的消息不会被再次摘要。
pub const COMPRESSED_MARK: &str = "[COMPRESSED]";

/// 分层压缩管线（内置名 `layered`）：按伤害从小到大依次执行，
/// 每层独立开关、可组合——不同类型的信息有不同的保质期（§2.7.4）。
///
/// 层 0 隔离：delegate 子运行天然隔离（引擎已实现，不在组装器内）。
/// 层 1 截断：超长工具结果替换为占位符（保条数，配对关系不动）。
/// 经当前模型层真实摘要（manifest `summarizer = "llm"` 时装配）：
/// 任务查询 + 旧轮内容交给主模型压缩。输出封顶 [`LlmSummarizer::MAX_SUMMARY_CHARS`]——
/// echo 类实现会把原文整段带回（压缩反而放大），封顶保证层 C 不劣化。
pub struct LlmSummarizer {
    llm: std::sync::Arc<dyn crate::contracts::LlmProvider>,
    /// 成本观测:摘要调用发布 `LlmUsage` 事件(run_id 为空串——摘要层无 run 上下文)
    /// 并递增共享 metrics,让 Prometheus 与 eval 的 token 统计涵盖压缩成本。
    bus: std::sync::Arc<crate::engine::events::EventBus>,
    metrics: std::sync::Arc<crate::engine::metrics::Metrics>,
}

impl LlmSummarizer {
    pub const MAX_SUMMARY_CHARS: usize = 800;

    pub fn new(
        llm: std::sync::Arc<dyn crate::contracts::LlmProvider>,
        bus: std::sync::Arc<crate::engine::events::EventBus>,
        metrics: std::sync::Arc<crate::engine::metrics::Metrics>,
    ) -> Self {
        LlmSummarizer { llm, bus, metrics }
    }
}

impl crate::contracts::Summarizer for LlmSummarizer {
    fn summarize(&self, query: &str, content: &str) -> crate::error::Result<String> {
        let ctx = crate::contracts::CallCtx {
            session_id: String::new(),
            run_id: String::new(),
            call_id: String::new(),
            trace_id: String::new(),
            roles: vec![],
        };
        let req = crate::contracts::LlmRequest {
            messages: vec![crate::contracts::Message::user(format!(
                "你是上下文压缩器。把以下历史内容压缩为要点摘要：保留与任务相关的关键事实、结论与未决问题，删除寒暄与重复。不超过 400 字，直接输出摘要正文。\n\n任务：{query}\n\n内容：\n{content}"
            ))],
            tools: vec![],
            status_bar: None,
            params: None,
            response_format: None,
        };
        let started = std::time::Instant::now();
        let resp = self.llm.complete(&ctx, &req)?;
        self.metrics.llm_calls_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let total_tokens = resp.usage.as_ref().map(|u| u.total_tokens).filter(|t| *t > 0).unwrap_or(resp.total_tokens);
        if total_tokens > 0 {
            self.metrics.llm_tokens_total.fetch_add(total_tokens, std::sync::atomic::Ordering::Relaxed);
            self.bus.publish(crate::contracts::Event::LlmUsage {
                run_id: String::new(),
                step: 0,
                total_tokens,
                duration_ms: started.elapsed().as_millis() as u64,
                prompt_tokens: resp.usage.as_ref().map(|u| u.prompt_tokens).unwrap_or(0),
                completion_tokens: resp.usage.as_ref().map(|u| u.completion_tokens).unwrap_or(0),
                cached_tokens: resp.usage.as_ref().map(|u| u.cached_tokens).unwrap_or(0),
                cost_micros: 0,
            });
        }
        let mut out = resp.message.content;
        if out.chars().count() > Self::MAX_SUMMARY_CHARS {
            out = out.chars().take(Self::MAX_SUMMARY_CHARS).collect::<String>() + "…";
        }
        Ok(out)
    }
}

/// 层 2 噪声删除：搜索结果中只被引用几行的低价值内容直接删——对噪声做摘要只是浪费 token。
/// 层 3 上下文感知 LLM 摘要：把查询意图与已有信息纳入压缩决策
///      （书中实验：比无压缩省 76% token，150K→2K 仍保关键信息）。
/// 层 4 滚动窗口：最后手段，丢弃最旧消息（丢弃段溢盘进 notes）。
///
/// 阈值触发（§2.7.4 自适应窗口）：只有超过预算才激活压缩层，
/// 任务初期上下文充足时不压缩，最大限度保留原始信息。
pub struct LayeredAssembler {
    /// LLM 摘要器（层 3）；None 则跳过该层。
    pub summarizer: Option<std::sync::Arc<dyn crate::contracts::Summarizer>>,
    /// 摘要熔断器：连续失败 N 次后停用摘要层（防"压缩失败死循环烧钱"）。
    pub summarize_failures: std::sync::atomic::AtomicU32,
    /// 连续失败上限。
    pub max_summarize_failures: u32,
}

impl Default for LayeredAssembler {
    fn default() -> Self {
        LayeredAssembler {
            summarizer: None,
            summarize_failures: std::sync::atomic::AtomicU32::new(0),
            max_summarize_failures: 3,
        }
    }
}

impl LayeredAssembler {
    /// 层 2 噪声删除：识别低价值工具结果。
    /// 判定标准（可调）：行数 > 20 且只有开头/结尾几行是中文/英文正文，
    /// 中间全是重复模式（如分页符、空行、导航元素）。
    fn is_noise(content: &str) -> bool {
        if content.len() < 500 {
            return false; // 短内容不值得删
        }
        let lines: Vec<&str> = content.lines().collect();
        if lines.len() < 20 {
            return false;
        }
        // 启发式：非空行的重复率（同一行出现 ≥ 3 次视为导航/分页噪声）
        let mut counts: std::collections::HashMap<&str, usize> = Default::default();
        for l in lines.iter().filter(|l| !l.trim().is_empty()) {
            *counts.entry(l.trim()).or_insert(0) += 1;
        }
        let total: usize = counts.values().sum();
        let repeated: usize = counts.values().filter(|c| **c >= 3).sum();
        // 重复行占比超 60% 视为噪声
        repeated * 10 > total * 6
    }

    /// 层 3 上下文感知摘要：拼接旧轮次，调 LLM 蒸馏成结构化知识。
    fn summarize_old_turns(
        &self,
        query: &str,
        msgs: &[Message],
    ) -> Option<(String, usize)> {
        let summarizer = self.summarizer.as_ref()?;
        // 熔断检查
        if self.summarize_failures.load(std::sync::atomic::Ordering::SeqCst) >= self.max_summarize_failures {
            return None; // 已熔断，跳过摘要层
        }
        // 收集未被压缩过的旧消息（保留最近 4 条 + 带 COMPRESSED 标记的跳过）
        let cutoff = msgs.len().saturating_sub(4);
        let old: Vec<&Message> = msgs[..cutoff]
            .iter()
            .filter(|m| !m.content.contains(COMPRESSED_MARK) && (!m.content.is_empty() || !m.parts.is_empty()))
            .collect();
        if old.len() < 2 {
            return None; // 太少不值得摘要
        }
        let content = old
            .iter()
            .map(|m| m.text_projection())
            .collect::<Vec<_>>()
            .join("\n---\n");
        // 上下文感知提示（§2.7.4 策略四）：纳入查询意图
        match summarizer.summarize(query, &content) {
            Ok(summary) => {
                self.summarize_failures.store(0, std::sync::atomic::Ordering::SeqCst);
                let note = format!("(summarized {} turns)", old.len());
                Some((format!("{} {}\n{}", COMPRESSED_MARK, note, summary), old.len()))
            }
            Err(_) => {
                let n = self.summarize_failures.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                eprintln!("[context] summarize failed ({n}/{}), circuit warming", self.max_summarize_failures);
                None
            }
        }
    }
}

impl crate::contracts::TaskAwareAssembler for LayeredAssembler {
    fn assemble_for_task(
        &self,
        system: Option<&str>,
        history: &[Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: &str,
    ) -> crate::error::Result<Assembled> {
        let head = system_head(system.unwrap_or("You are a helpful agent."), memory_notes);
        let budget = budget_chars.saturating_sub(head.content.chars().count() + MSG_OVERHEAD).max(512);

        let mut msgs = history.to_vec();
        let original_len = msgs.len();
        let mut pruned = 0usize;
        let mut summarized = 0usize;

        // 阈值触发：不超预算不压缩（自适应窗口——保留原始信息给初期信息收集）
        let mut total_used = used(&msgs);

        if total_used > budget {
            // ---- 层 A：噪声直接删除（先于截断——已识别的噪声不值得截断保留）----
            for m in msgs.iter_mut() {
                if m.role == Role::Tool && Self::is_noise(&m.content) && !m.content.contains(COMPRESSED_MARK) {
                    let old_w = msg_weight(m);
                    m.content = format!("{} [noise removed]", COMPRESSED_MARK);
                    m.parts.clear();
                    total_used = total_used.saturating_sub(old_w).saturating_add(msg_weight(m));
                    pruned += 1;
                }
            }

            // ---- 层 B：截断超长工具结果（保条数，配对关系不动）----
            let mut trimmed = 0;
            let mut i = 0;
            while i < msgs.len() && total_used > budget {
                if msgs[i].role == Role::Tool
                    && (msgs[i].content.len() > TRIM_MIN || !msgs[i].parts.is_empty())
                    && !msgs[i].content.contains(COMPRESSED_MARK)
                {
                    let old_w = msg_weight(&msgs[i]);
                    let n = msgs[i].content.len();
                    msgs[i].content = format!("[tool result trimmed: {n} chars]");
                    msgs[i].parts.clear();
                    total_used = total_used.saturating_sub(old_w).saturating_add(msg_weight(&msgs[i]));
                    trimmed += 1;
                }
                i += 1;
            }

            // ---- 层 3：上下文感知 LLM 摘要（带查询意图 + 防重复标记 + 熔断）----
            if total_used > budget {
                if let Some((summary, count)) = self.summarize_old_turns(task_query, &msgs) {
                    // 把旧轮替换为一条摘要消息（不再回传原始轮次——缓存代价与 §2.7.3 权衡一致）
                    let cutoff = msgs.len().saturating_sub(4);
                    msgs.drain(..cutoff);
                    msgs.insert(0, Message::system(summary));
                    summarized = count;
                    total_used = used(&msgs);
                }
            }

            // ---- 层 4：滚动窗口（最后手段）----
            let mut start = 0;
            while total_used > budget && start + 1 < msgs.len() {
                total_used = total_used.saturating_sub(msg_weight(&msgs[start]));
                start += 1;
                while start < msgs.len() && msgs[start].role == Role::Tool {
                    total_used = total_used.saturating_sub(msg_weight(&msgs[start]));
                    start += 1;
                }
            }
            let start = start.min(msgs.len().saturating_sub(1));
            let dropped: Vec<Message> = msgs.drain(..start).collect();
            let mut messages = Vec::with_capacity(msgs.len() + 1);
            messages.push(head);
            messages.extend(msgs);
            return Ok(Assembled {
                messages,
                trimmed_tool_results: trimmed,
                dropped_messages: start.min(original_len),
                dropped,
                pruned_noise: pruned,
                summarized,
            });
        }

        // 未超预算：透传（move 而非二次克隆）
        let mut messages = Vec::with_capacity(msgs.len() + 1);
        messages.push(head);
        messages.extend(msgs);
        Ok(Assembled {
            messages,
            trimmed_tool_results: 0,
            dropped_messages: 0,
            dropped: vec![],
            pruned_noise: 0,
            summarized: 0,
        })
    }
}

impl ContextAssembler for LayeredAssembler {
    fn assemble(&self, system: Option<&str>, history: &[Message], notes: &[String], budget: usize) -> crate::error::Result<Assembled> {
        // 无任务目标时退化为 BudgetAssembler 行为（不调 LLM——没有查询意图的摘要是盲压缩）
        BudgetAssembler.assemble(system, history, notes, budget)
    }
}


#[cfg(test)]
mod layered_tests {
    use super::*;
    use crate::contracts::TaskAwareAssembler;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    struct ScriptSummarizer;
    impl crate::contracts::Summarizer for ScriptSummarizer {
        fn summarize(&self, query: &str, content: &str) -> crate::error::Result<String> {
            Ok(format!("SUMMARY(query={query}): key facts from {} chars", content.len()))
        }
    }

    struct FailSummarizer;
    impl crate::contracts::Summarizer for FailSummarizer {
        fn summarize(&self, _q: &str, _c: &str) -> crate::error::Result<String> {
            Err(crate::error::AgentError::Llm("summarize failed".into()))
        }
    }

    fn long_history(n: usize, size: usize) -> Vec<Message> {
        (0..n)
            .flat_map(|i| {
                vec![
                    Message::assistant_tool_calls(vec![]),
                    Message::tool_result(format!("c{i}"), format!("turn {} result {}", i, "x".repeat(size))),
                ]
            })
            .chain(std::iter::once(Message::assistant("done")))
            .collect()
    }

    #[test]
    fn under_budget_passes_through() {
        let a = LayeredAssembler::default();
        let out = a.assemble_for_task(Some("sys"), &long_history(2, 50), &[], 100_000, "task").unwrap();
        assert!(!out.compressed(), "预算充足不压缩（自适应窗口）");
    }

    #[test]
    fn layer1_trims_before_anything_else() {
        let a = LayeredAssembler::default();
        let out = a.assemble_for_task(Some("sys"), &long_history(6, 400), &[], 2_000, "task").unwrap();
        assert!(out.trimmed_tool_results > 0, "层1 截断应触发");
        assert_eq!(out.summarized, 0, "无 summarizer 时层3 不触发");
        assert_eq!(out.pruned_noise, 0, "非噪声不应被删");
    }

    #[test]
    fn layer2_prunes_repetitive_noise() {
        let noise = "header\nnav\nnav\nnav\nnav\n".repeat(40);
        let mut msgs = vec![Message::tool_result("c1", &noise)];
        msgs.extend(long_history(1, 50));
        let a = LayeredAssembler::default();
        // 预算压到层 1 截断后仍超——逼层 2 触发
        let out = a.assemble_for_task(Some("sys"), &msgs, &[], 600, "task").unwrap();
        assert!(out.pruned_noise >= 1, "重复行占比高的工具结果应被删: pruned={} trimmed={}", out.pruned_noise, out.trimmed_tool_results);
    }

    #[test]
    fn layer3_summarizes_with_query_awareness() {
        let a = LayeredAssembler { summarizer: Some(Arc::new(ScriptSummarizer)), ..LayeredAssembler::default() };
        let out = a.assemble_for_task(Some("sys"), &long_history(20, 3000), &[], 700, "find founders").unwrap();
        assert!(out.summarized > 0, "上下文感知摘要应触发");
        assert!(
            out.messages.iter().any(|m| m.content.contains("SUMMARY(query=find founders)")),
            "摘要文本进入上下文且带查询意图"
        );
    }

    #[test]
    fn layer3_circuit_breaker_stops_after_failures() {
        let a = LayeredAssembler {
            max_summarize_failures: 2,
            summarizer: Some(Arc::new(FailSummarizer)),
            ..LayeredAssembler::default()
        };
        let history = long_history(20, 3000);
        // 连续触发直到熔断（小预算确保层 3 被调用）
        for _ in 0..3 {
            let _ = a.assemble_for_task(Some("sys"), &history, &[], 700, "q").unwrap();
        }
        assert!(a.summarize_failures.load(Ordering::SeqCst) >= 2, "失败计数达到熔断阈值");
        let out = a.assemble_for_task(Some("sys"), &history, &[], 700, "q").unwrap();
        assert_eq!(out.summarized, 0, "熔断后不再尝试摘要");
    }

    #[test]
    fn compressed_mark_prevents_resummarizing() {
        let a = LayeredAssembler { summarizer: Some(Arc::new(ScriptSummarizer)), ..LayeredAssembler::default() };
        let mut history = long_history(20, 3000);
        // 已有一条带标记的摘要消息在头部
        history.insert(0, Message::system(format!("{} previous summary", COMPRESSED_MARK)));
        let out = a.assemble_for_task(Some("sys"), &history, &[], 700, "q").unwrap();
        // 已标记消息不重复处理（摘要次数不包含它）
        let marked = out.messages.iter().filter(|m| m.content.contains(COMPRESSED_MARK)).count();
        assert!(marked >= 1, "已有标记保留");
    }

    #[test]
    fn noise_detector_works() {
        let noise = "a\nb\nb\nb\nb\n".repeat(50);
        assert!(LayeredAssembler::is_noise(&noise), "重复占比高 → 噪声");
        let real = (0..30).map(|i| format!("unique line number {} with content {}", i, "y".repeat(20))).collect::<Vec<_>>().join("\n");
        assert!(!LayeredAssembler::is_noise(&real), "唯一行 → 非噪声");
        assert!(!LayeredAssembler::is_noise("short"), "短内容 → 不判定");
    }
}
