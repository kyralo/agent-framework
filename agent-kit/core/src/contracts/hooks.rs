use crate::contracts::model::{CallCtx, LlmRequest, LlmResponse, ToolCall, ToolResult};
use crate::error::Result;

/// 拦截点。多实现槽位(hooks/intercept)。三类挂点:
///
/// | 挂点 | 拦截? | 改写? | fail 语义 |
/// |---|---|---|---|
/// | run 级(before_run) | ✓ 拦整个任务 | ✗ | fail-closed(拦截即任务不执行) |
/// | LLM 级(before_llm) | ✓ 拦本次调用 | ✓ 可改写请求(脱敏/审计) | 改写失败用原文(不因 hook 故障阻断) |
/// | 工具级(before_tool) | ✓ 拦本次调用 | ✗ | 同上 |
///
/// 所有 before 在对应动作前同步顺序执行;after 只观察不拦截。
pub trait Hook: Send + Sync {
    fn name(&self) -> &str;

    /// run 开始前:返回 Err 拦截整个任务(配额/黑名单/内容准入)。
    fn before_run(&self, _ctx: &CallCtx, _input: &str) -> Result<()> {
        Ok(())
    }
    /// run 结束后(终态:finished/failed):任务级审计。
    fn after_run(&self, _ctx: &CallCtx, _state: &crate::contracts::model::RunState) {}

    /// 模型调用前:返回 Err 拦截本次调用;
    /// 返回 Some(req) 用改写后的请求替换原文(脱敏/prompt 注入检查后修复)。
    fn before_llm(&self, _ctx: &CallCtx, _req: &LlmRequest) -> Result<Option<LlmRequest>> {
        Ok(None)
    }
    /// 模型调用后:观察响应(prompt 审计/成本核对)。流式增量不经过此挂点。
    fn after_llm(&self, _ctx: &CallCtx, _req: &LlmRequest, _resp: &LlmResponse) {}

    /// 工具调用前:返回 Err 即拦截本次工具调用。
    fn before_tool(&self, _ctx: &CallCtx, _call: &ToolCall) -> Result<()> {
        Ok(())
    }
    fn after_tool(&self, _ctx: &CallCtx, _call: &ToolCall, _result: &ToolResult) {}

    /// 运行挂起/恢复(审批流通知)。只观察。
    fn on_suspend(&self, _ctx: &CallCtx, _reason: &str) {}
    fn on_resume(&self, _ctx: &CallCtx, _approved: bool) {}

    /// 上下文组装后、发送前(组装 = system 头 + 历史 + status_bar 已拼好):
    /// 可原地改写(合规声明注入/敏感信息出站脱敏)。
    /// **前缀稳定性警示**:只应改 messages[0](system 头)或追加尾部消息;
    /// 改写历史中段会破坏增量传输的前缀匹配与 KV Cache——引擎不阻止,由 hook 作者负责。
    fn on_context(&self, _ctx: &CallCtx, _req: &mut LlmRequest) -> Result<()> {
        Ok(())
    }

    /// 记忆写入(三条路径,source 区分):返回 Err 拒绝写入(隐私策略/黑名单)。
    fn on_memory_write(&self, _ctx: &CallCtx, _source: MemorySource, _key: &str, _value: &str) -> Result<()> {
        Ok(())
    }
    /// 记忆读取后、注入上下文前:可从 results 移除条目(出站脱敏/按租户过滤)。
    fn on_memory_read(&self, _ctx: &CallCtx, _query: &str, _results: &mut Vec<String>) {}
}

/// 记忆写入路径来源(隐私/审计策略常需要区分)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemorySource {
    /// 模型经 memory_write 工具写入。
    Model,
    /// 引擎自动记忆(如 run 结束存 last_answer)。
    Engine,
    /// 经验自动沉淀(成功的非平凡 run)。
    Experience,
}
