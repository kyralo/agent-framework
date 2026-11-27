use crate::contracts::model::{CallCtx, LlmDelta, LlmRequest, LlmResponse};
use crate::error::Result;

/// 模型层。单实现槽位。
pub trait LlmProvider: Send + Sync {
    fn name(&self) -> &str;
    fn complete(&self, ctx: &CallCtx, req: &LlmRequest) -> Result<LlmResponse>;

    /// 是否提供真正的流式增量（决定前端能否看到逐段输出）。
    fn streams(&self) -> bool {
        false
    }

    /// 流式调用：增量文本经 `on_delta` 发出，返回值等价于 [`complete`](Self::complete) 的结果。
    ///
    /// 默认实现退化为非流式：调用 [`complete`](Self::complete) 后一次性发出全部文本，
    /// 这样旧实现不改代码就获得统一的"一次增量"事件流。
    fn complete_stream(
        &self,
        ctx: &CallCtx,
        req: &LlmRequest,
        on_delta: &mut dyn FnMut(&str) -> Result<()>,
    ) -> Result<LlmResponse> {
        let resp = self.complete(ctx, req)?;
        if !resp.message.content.is_empty() {
            on_delta(&resp.message.content)?;
        }
        Ok(resp)
    }

    /// v2 流式调用：文本 / 推理 / 工具调用分片统一经 `on_delta` 发出。
    /// 默认实现回退到 legacy 文本流，旧 provider 不改代码即可继续工作。
    fn complete_stream_events(
        &self,
        ctx: &CallCtx,
        req: &LlmRequest,
        on_delta: &mut dyn FnMut(LlmDelta) -> Result<()>,
    ) -> Result<LlmResponse> {
        self.complete_stream(ctx, req, &mut |text| on_delta(LlmDelta::Text(text.to_string())))
    }
}
