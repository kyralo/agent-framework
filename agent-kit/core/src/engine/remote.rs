//! 经消息管线转发给扩展实现的槽位代理。超时由引擎强制执行。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::contracts::{CallCtx, LlmProvider, LlmRequest, LlmResponse, Message, Tool, ToolResult, ToolSpec};
use crate::engine::transport::PluginConn;
use crate::error::{AgentError, Result};

/// 模型层代理。扩展出错或超时时按 manifest 的 fallback 回退到内置实现。
///
/// 插件声明 `incremental_history` 能力时，llm 请求按"基准 id + 后缀"发送：
/// 内核缓存上一次发出的消息快照，当前历史仍是它的追加式延伸时只发新增部分，
/// 插件侧缓存重建全量；前缀不再匹配（上下文被压缩改写、换运行等）或插件
/// 回 `history_miss` 时，回退为一次全量发送并开启新的基准线。
pub struct RemoteLlm {
    plugin: Arc<PluginConn>,
    /// 降级链:主插件失败(断路器打开/重试耗尽)后按序尝试;末位通常是 builtin。
    chain: Vec<Arc<dyn LlmProvider>>,
    timeout: Duration,
    label: String,
    /// 失败自动重试次数（指数退避）；0 = 不重试。默认 0（由 manifest 或代码设置）。
    retries: u32,
    /// 重试基准等待时长。
    retry_wait: Duration,
    /// 断路器：滑动窗口失败率超阈值后打开，拒绝调用；冷却后半开探测。
    breaker: crate::engine::circuit::CircuitBreaker,
    /// 增量快照按 run_id 分槽（LRU，最多 8 个运行）：并行 delegate 子运行共用同一连接时
    /// 各自保有基准线，不会互相挤成全量重发。
    history: Mutex<HistoryCache>,
}

/// 增量历史的基准线：epoch 单调递增组成基准 id，snapshot 是已发给插件的完整消息。
#[derive(Default)]
struct HistoryLine {
    epoch: u64,
    snapshot: Vec<Message>,
}

impl HistoryLine {
    fn id(&self) -> String {
        format!("h{}", self.epoch)
    }
}

#[derive(Default)]
struct HistoryCache {
    order: Vec<String>,
    lines: BTreeMap<String, HistoryLine>,
    /// 连接级全局单调计数：基准 id 在整条连接上唯一（并行子运行互不碰撞）。
    next_epoch: u64,
}

impl HistoryCache {
    fn touch(&mut self, run_id: &str) -> &mut HistoryLine {
        if !self.lines.contains_key(run_id) {
            self.order.push(run_id.to_string());
            while self.order.len() > 8 {
                let evict = self.order.remove(0);
                self.lines.remove(&evict);
            }
        }
        self.lines.entry(run_id.to_string()).or_default()
    }

    fn open_line(&mut self, run_id: &str) -> &mut HistoryLine {
        self.touch(run_id);
        self.next_epoch += 1;
        let epoch = self.next_epoch;
        let line = self.lines.get_mut(run_id).expect("touched");
        line.epoch = epoch;
        line
    }
}


/// 前缀匹配(跳过第一条消息的内容比较):条数与 [1..n] 逐条相等,
/// 且第一条 role 相同(内容可不同——hook 改写 system 属预期)。
fn prefix_match_skipping_head(req: &[Message], snapshot: &[Message]) -> bool {
    if req.len() < snapshot.len() {
        return false;
    }
    if req.first().map(|m| m.role) != snapshot.first().map(|m| m.role) {
        return false;
    }
    req[1..snapshot.len()] == snapshot[1..]
}

impl RemoteLlm {
    pub fn new(plugin: Arc<PluginConn>, fallback: Option<Arc<dyn LlmProvider>>, timeout: Duration) -> Self {
        let chain = fallback.into_iter().collect();
        Self::with_chain(plugin, chain, timeout, 0)
    }

    pub fn with_retries(plugin: Arc<PluginConn>, fallback: Option<Arc<dyn LlmProvider>>, timeout: Duration, retries: u32) -> Self {
        let chain = fallback.into_iter().collect();
        Self::with_chain(plugin, chain, timeout, retries)
    }

    /// 降级链构造:chain 非空时逐层降级(主插件 → chain[0] → chain[1] → …)。
    pub fn with_chain(plugin: Arc<PluginConn>, chain: Vec<Arc<dyn LlmProvider>>, timeout: Duration, retries: u32) -> Self {
        let label = format!("plugin:{}", plugin.name);
        RemoteLlm { plugin, chain, timeout, label, retries, retry_wait: Duration::from_secs(1), breaker: crate::engine::circuit::CircuitBreaker::new(10, 0.6, Duration::from_secs(30)), history: Mutex::new(HistoryCache::default()) }
    }

    fn base_of(&self, run_id: &str, req: &LlmRequest) -> Option<(String, usize, usize)> {
        // 返回 (基准 id, 基准条数, 本次消息条数)；None 表示需要全量发送。
        let mut cache = self.history.lock().ok()?;
        let line = cache.touch(run_id);
        if line.snapshot.is_empty() || req.messages.len() < line.snapshot.len() {
            return None;
        }
        // 前缀比较跳过 messages[0](system 头):hook 的 on_context/before_llm
        // 常只改 system(合规注入/脱敏)——历史中段未动则增量基准线保持,
        // 慢的 system 变化不触发全量重发(KV Cache 的 system 段本每 run 各异)。
        if !prefix_match_skipping_head(&req.messages, &line.snapshot) {
            return None;
        }
        let id = line.id();
        let count = line.snapshot.len();
        Some((id, count, req.messages.len()))
    }

    fn remember_full(&self, run_id: &str, req: &LlmRequest) -> String {
        if let Ok(mut cache) = self.history.lock() {
            let line = cache.open_line(run_id);
            line.snapshot = req.messages.clone();
            return line.id();
        }
        "h0".to_string()
    }

    fn remember_suffix(&self, run_id: &str, req: &LlmRequest) {
        if let Ok(mut cache) = self.history.lock() {
            let line = cache.touch(run_id);
            line.snapshot = req.messages.clone();
        }
    }

    /// 组装请求 payload。增量时 `messages` 只含新增后缀，并带 `history_base`；
    /// 定义性全量发送同样带 `history_base`（count == messages.len()），插件据此建缓存。
    fn build_payload(&self, run_id: &str, req: &LlmRequest) -> Value {
        let mut payload = json!({ "messages": req.messages, "tools": req.tools });
        if !self.plugin.capabilities.incremental_history {
            return payload;
        }
        match self.base_of(run_id, req) {
            Some((id, count, total)) if total > count => {
                payload["history_base"] = json!({ "id": id, "count": count });
                payload["messages"] = json!(req.messages[count..]);
                self.remember_suffix(run_id, req);
            }
            _ => {
                let id = self.remember_full(run_id, req);
                payload["history_base"] = json!({ "id": id, "count": req.messages.len(), "defining": true });
            }
        }
        payload
    }

    fn is_history_miss(err: &AgentError) -> bool {
        match err {
            AgentError::Remote(code, _) => code == "history_miss",
            _ => err.to_string().contains("history_miss"), // 兜底：经降级等路径包装过的错误
        }
    }
}

impl LlmProvider for RemoteLlm {
    fn name(&self) -> &str {
        &self.label
    }

    fn complete(&self, ctx: &CallCtx, req: &LlmRequest) -> Result<LlmResponse> {
        self.call_remote(ctx, req, None)
    }

    fn streams(&self) -> bool {
        self.plugin.capabilities.streaming
    }

    fn complete_stream(&self, ctx: &CallCtx, req: &LlmRequest, on_delta: &mut dyn FnMut(&str) -> Result<()>) -> Result<LlmResponse> {
        self.call_remote(ctx, req, Some(on_delta))
    }
}

impl RemoteLlm {
    /// 插件声明 streaming 能力时，`llm.delta` 事件帧作为增量经 `on_delta` 转发；
    /// 否则（或传入 None 时）走普通阻塞调用。插件回 `history_miss` 时全量重发一次。
    fn call_remote(
        &self,
        ctx: &CallCtx,
        req: &LlmRequest,
        mut on_delta: Option<&mut dyn FnMut(&str) -> Result<()>>,
    ) -> Result<LlmResponse> {
        let outcome = self.execute(ctx, req, self.build_payload(&ctx.run_id, req), &mut on_delta);
        let value = match outcome {
            Ok(v) => v,
            Err(e) if !Self::is_history_miss(&e) => {
                // 降级链:按序尝试,首个成功即返回;全挂则上抛最后一个错误。
                let mut last = e;
                for fb in &self.chain {
                    crate::elog!("[llm] {} failed ({}); falling back to {}", self.label, last, fb.name());
                    match fb.complete(ctx, req) {
                        Ok(resp) => {
                            if let Some(sink) = &mut on_delta {
                                if !resp.message.content.is_empty() {
                                    sink(&resp.message.content)?;
                                }
                            }
                            return Ok(resp);
                        }
                        Err(e2) => last = e2,
                    }
                }
                return Err(last);
            }
            // 插件缓存未命中（可能被逐出）：全量重发一次，新基准线。
            Err(e) => {
                eprintln!("[llm] {} history base missed ({e}); resending full history", self.label);
                let full = json!({
                    "messages": req.messages,
                    "tools": req.tools,
                    "history_base": { "id": self.remember_full(&ctx.run_id, req), "count": req.messages.len(), "defining": true },
                });
                self.execute(ctx, req, full, &mut on_delta)?
            }
        };
        match serde_json::from_value::<LlmResponse>(value) {
            Ok(resp) => Ok(resp),   // 插件上报的 total_tokens 由 serde 带出;未上报 default 0
            Err(e) => Err(e.into()),
        }
    }

    fn execute(
        &self,
        ctx: &CallCtx,
        req: &LlmRequest,
        payload: Value,
        on_delta: &mut Option<&mut dyn FnMut(&str) -> Result<()>>,
    ) -> Result<Value> {
        if !self.breaker.allow() {
            return Err(AgentError::Pipeline(format!("{} circuit breaker open", self.label)));
        }
        let mut last_err = None;
        for attempt in 0..=self.retries {
            if attempt > 0 {
                let wait = self.retry_wait.mul_f64(2f64.powi(attempt as i32 - 1));
                eprintln!("[llm] {} attempt {} failed, retrying in {:?}", self.label, attempt, wait);
                std::thread::sleep(wait);
            }
            let p = if attempt == 0 { payload.clone() } else { payload.clone() };
            let result = match on_delta {
                Some(sink) => {
                    let mut on_payload = |v: &Value| -> Result<()> {
                        let text = v.get("text").and_then(Value::as_str).unwrap_or("");
                        if !text.is_empty() { sink(text)?; }
                        Ok(())
                    };
                    self.plugin.call_streaming("llm", "complete", &ctx.trace_id, p, self.timeout, &mut on_payload)
                }
                None => {
                    let _ = req;
                    self.plugin.call_timeout("llm", "complete", &ctx.trace_id, p, self.timeout)
                }
            };
            match result {
                Ok(v) => {
                    self.breaker.record(true);
                    return Ok(v);
                }
                Err(e) if Self::is_history_miss(&e) => return Err(e),
                Err(e) => {
                    self.breaker.record(false);
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| AgentError::Pipeline("unreachable".to_string())))
    }
}

/// 插件在握手时声明的一个工具。调用超过 `spec.timeout_ms` 即断开等待，向模型返回错误结果。
pub struct RemoteTool {
    plugin: Arc<PluginConn>,
    spec: ToolSpec,
}

impl RemoteTool {
    pub fn new(plugin: Arc<PluginConn>, spec: ToolSpec) -> Self {
        RemoteTool { plugin, spec }
    }
}

impl Tool for RemoteTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn invoke(&self, ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let payload = json!({
            "name": self.spec.name,
            "arguments": args,
            "run_id": ctx.run_id,
            "idempotency_key": ctx.idempotency_key(),
            "roles": ctx.roles,
        });
        let timeout = Duration::from_millis(self.spec.timeout_ms.max(1));
        let value = self.plugin.call_timeout("tools", "invoke", &ctx.trace_id, payload, timeout)?;
        Ok(serde_json::from_value(value)?)
    }
}

// ================================================================ 管线扩展代理:permission / hooks

/// 权限策略代理(§槽位接通):扩展经管线提供权限规则。
///
/// fail-closed 语义:插件超时/失败/返回未知裁决 → 一律 Deny——
/// 权限插件挂了就放行等于没有权限(与 llm 的 fail-open 降级相反)。
/// 权限在每次工具调用的热路径:短超时 + 无重试。
pub struct RemotePermission {
    plugin: Arc<PluginConn>,
    timeout: Duration,
}

impl RemotePermission {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemotePermission { plugin, timeout: Duration::from_millis(2000) }
    }
}

impl crate::contracts::PermissionPolicy for RemotePermission {
    fn check(&self, ctx: &crate::contracts::CallCtx, spec: &ToolSpec, args: &Value) -> crate::contracts::Decision {
        use crate::contracts::Decision;
        let payload = json!({
            "tool": spec.name,
            "side_effect": spec.side_effect,
            "args": args,
            "roles": ctx.roles,
            "run_id": ctx.run_id,
        });
        let outcome = self.plugin.call_timeout("permission", "check", &ctx.trace_id, payload, self.timeout);
        match outcome {
            Ok(v) => match v.get("decision").and_then(Value::as_str) {
                Some("allow") => Decision::Allow,
                Some("ask") => Decision::Ask(
                    v.get("reason").and_then(Value::as_str).unwrap_or("plugin asks for approval").to_string(),
                ),
                Some("deny") => Decision::Deny(
                    v.get("reason").and_then(Value::as_str).unwrap_or("plugin denied").to_string(),
                ),
                other => Decision::Deny(format!("permission plugin returned unknown decision {other:?}")),
            },
            Err(e) => Decision::Deny(format!("permission plugin unavailable (fail-closed): {e}")),
        }
    }
}

/// Hook 代理(§intercept 模式):before/after 跨进程插桩。
///
/// fail-open 语义:插件失败 → before 返回 Ok(不拦截)、after 跳过——
/// 观测类扩展不应因其故障阻断主流程(与权限相反)。
pub struct RemoteHook {
    plugin: Arc<PluginConn>,
    timeout: Duration,
}

impl RemoteHook {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemoteHook { plugin, timeout: Duration::from_millis(2000) }
    }
}

impl crate::contracts::Hook for RemoteHook {
    fn name(&self) -> &str {
        "remote-hook"
    }

    fn before_run(&self, ctx: &crate::contracts::CallCtx, input: &str) -> Result<()> {
        let payload = json!({ "event": "run", "phase": "before", "input": input, "run_id": ctx.run_id });
        match self.plugin.call_timeout("hooks", "on_run", &ctx.trace_id, payload, self.timeout) {
            Ok(v) => {
                if v.get("intercept").is_some() {
                    return Err(AgentError::Tool(v.get("intercept").and_then(Value::as_str).unwrap_or("intercepted").to_string()));
                }
                Ok(())
            }
            Err(_) => Ok(()),  // fail-open
        }
    }

    fn after_run(&self, ctx: &crate::contracts::CallCtx, state: &crate::contracts::model::RunState) {
        let payload = json!({ "event": "run", "phase": "after", "run_id": state.run_id,
            "status": format!("{:?}", state.status), "steps": state.steps,
            "answer_preview": &state.answer.clone().unwrap_or_default()[..state.answer.clone().unwrap_or_default().len().min(120)] });
        let _ = self.plugin.call_timeout("hooks", "on_run", &ctx.trace_id, payload, self.timeout);
    }

    fn before_llm(&self, ctx: &crate::contracts::CallCtx, req: &LlmRequest) -> Result<Option<LlmRequest>> {
        let payload = json!({ "event": "llm", "phase": "before",
            "run_id": ctx.run_id,
            "messages": req.messages, "tools": req.tools });
        match self.plugin.call_timeout("hooks", "on_llm", &ctx.trace_id, payload, self.timeout) {
            Ok(v) => {
                if v.get("intercept").is_some() {
                    return Err(AgentError::Tool(v.get("intercept").and_then(Value::as_str).unwrap_or("intercepted").to_string()));
                }
                // hook 可返回改写后的请求(带 messages 字段即视为改写)
                if v.get("messages").is_some() {
                    if let Ok(rewritten) = serde_json::from_value::<LlmRequest>(v.clone()) {
                        return Ok(Some(rewritten));
                    }
                }
                Ok(None)
            }
            Err(_) => Ok(None),  // fail-open:hook 故障不改写
        }
    }

    fn after_llm(&self, ctx: &crate::contracts::CallCtx, req: &LlmRequest, resp: &LlmResponse) {
        let payload = json!({ "event": "llm", "phase": "after", "run_id": ctx.run_id,
            "response_preview": &resp.message.content[..resp.message.content.len().min(120)],
            "tool_calls": resp.message.tool_calls.len() });
        let _ = self.plugin.call_timeout("hooks", "on_llm", &ctx.trace_id, payload, self.timeout);
    }

    fn before_tool(&self, ctx: &crate::contracts::CallCtx, call: &crate::contracts::ToolCall) -> Result<()> {
        let payload = json!({
            "phase": "before",
            "tool": call.name,
            "arguments": call.arguments,
            "call_id": call.id,
            "run_id": ctx.run_id,
        });
        match self.plugin.call_timeout("hooks", "on_tool", &ctx.trace_id, payload, self.timeout) {
            Ok(v) => {
                // 插件可返回 {"intercept": "reason"} 拦截本次调用
                if v.get("intercept").is_some() {
                    return Err(AgentError::Tool(
                        v.get("intercept").and_then(Value::as_str).unwrap_or("intercepted by hook").to_string(),
                    ));
                }
                Ok(())
            }
            Err(_) => Ok(()), // fail-open: 观测失败不阻断
        }
    }

    fn after_tool(&self, ctx: &crate::contracts::CallCtx, call: &crate::contracts::ToolCall, result: &ToolResult) {
        let payload = json!({
            "phase": "after",
            "tool": call.name,
            "call_id": call.id,
            "run_id": ctx.run_id,
            "content_preview": &result.content[..result.content.len().min(200)],
            "is_error": result.is_error,
        });
        let _ = self.plugin.call_timeout("hooks", "on_tool", &ctx.trace_id, payload, self.timeout);
    }
}
