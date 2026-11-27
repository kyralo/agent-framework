//! 经验沉淀闭环（《深入理解 AI Agent》§9.2 持续进化）。
//!
//! run 结束后自动评估：任务成功且有非平凡路径（>1 步或多工具）时，
//! 把有价值的经验存入记忆系统（打 experience 标签）——下次 recall 注入。
//! 这是书中"睡眠学习"的最小实现：知识通道的半自动闭环。
//!
//! 经验条目格式（EnhancedNote）：
//!   tags: ["experience"]
//!   text: "任务 {input} 成功完成（{steps} 步，{tools} 个工具）。路径：..."


/// 判断一次 run 是否有值得沉淀的经验。
/// 条件：成功完成 + 路径非平凡（步数 > 1 或用了工具）——一步直达的没有经验价值。
pub fn should_memorialize(state: &crate::contracts::RunState) -> bool {
    if state.status != crate::contracts::RunStatus::Finished {
        return false;
    }
    let used_tools = state
        .messages
        .iter()
        .any(|m| m.role == crate::contracts::Role::Tool);
    state.steps > 1 || used_tools
}

/// 生成经验条目文本（EnhancedNote 格式）。
pub fn experience_text(state: &crate::contracts::RunState) -> String {
    let tool_calls: Vec<String> = state
        .messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .map(|tc| tc.name.clone())
        .collect();
    let tool_summary = if tool_calls.is_empty() {
        "no tools".to_string()
    } else {
        let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
        for t in &tool_calls {
            *counts.entry(t.as_str()).or_insert(0) += 1;
        }
        counts
            .iter()
            .map(|(k, v)| format!("{k}×{v}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    // 截断 input 防止超长(按字符截断,字节切片会在多字节 UTF-8 边界处 panic)
    let input_preview = if state.input.chars().count() > 120 {
        format!("{}...", state.input.chars().take(120).collect::<String>())
    } else {
        state.input.clone()
    };
    format!(
        "Task '{}' completed in {} steps using tools: {}. Answer: {}",
        input_preview,
        state.steps,
        tool_summary,
        state.answer.as_deref().unwrap_or("").chars().take(100).collect::<String>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{Message, RunStatus};
    use serde_json::json;

    fn state(steps: u32, with_tools: bool, status: RunStatus) -> crate::contracts::RunState {
        let mut messages = vec![Message::user("deploy the service")];
        if with_tools {
            messages.push(Message::assistant_tool_calls(vec![crate::contracts::ToolCall {
                id: "t1".into(),
                name: "file_read".into(),
                arguments: json!({}),
            }]));
            messages.push(Message::tool_result("t1", "content"));
        }
        messages.push(Message::assistant("deployed successfully"));
        crate::contracts::RunState {
            run_id: "r-1".into(),
            parent_run_id: None,
            session_id: "s".into(),
            profile: "default".into(),
            depth: 0,
            input: "deploy the service".into(),
            messages,
            notes: vec![],
            steps,
            cursor: crate::contracts::Cursor::Done,
            status,
            pending_calls: vec![],
            answer: Some("deployed successfully".into()),
            suspended: None,
            approved_call: None,
            roles: vec![],
            todos: vec![],
            revisions: 0,
            output_retries: 0,
            used_tokens: 0,
            used_cost_micros: 0,
            started_at_ms: 0,
            continue_session: false,
            state_version: crate::contracts::RUN_STATE_VERSION,
            failure: None,
        }
    }

    #[test]
    fn memorialize_only_nontrivial_success() {
        // 成功 + 多步 → 有经验价值
        assert!(should_memorialize(&state(3, false, RunStatus::Finished)));
        // 成功 + 用了工具 → 有经验价值
        assert!(should_memorialize(&state(1, true, RunStatus::Finished)));
        // 成功但一步直达无工具 → 不值得
        assert!(!should_memorialize(&state(1, false, RunStatus::Finished)));
        // 失败 → 不沉淀
        assert!(!should_memorialize(&state(3, true, RunStatus::Failed)));
    }

    #[test]
    fn experience_text_includes_summary() {
        let text = experience_text(&state(3, true, RunStatus::Finished));
        assert!(text.contains("deploy the service"), "{}", text);
        assert!(text.contains("3 steps"));
        assert!(text.contains("file_read×1"));
        assert!(text.contains("deployed successfully"));
    }

    #[test]
    fn experience_text_cjk_input_does_not_panic() {
        // 超过 120 字节的中文输入:字节切片会 panic 在多字节字符边界内
        let mut s = state(2, false, RunStatus::Finished);
        s.input = "排查线上告警".repeat(40);
        let text = experience_text(&s);
        assert!(text.contains("排查线上告警"));
    }
}
