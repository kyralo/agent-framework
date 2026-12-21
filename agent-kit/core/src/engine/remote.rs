//! 经消息管线转发给扩展实现的槽位代理。超时由引擎强制执行。

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::contracts::{CallCtx, LlmDelta, LlmProvider, LlmRequest, LlmResponse, Message, ModelParams, ResponseFormat, Tool, ToolCallDelta, ToolResult, ToolSpec};
use crate::engine::transport::PluginConn;
use crate::error::{AgentError, Result};

/// 模型层代理。扩展出错或超时时按 manifest 的 fallback 回退到内置实现。
///
/// 插件声明 `incremental_history` 能力时，llm 请求按"基准 id + 后缀"发送：
/// 内核缓存上一次发出的消息快照，当前历史仍是它的追加式延伸时只发新增部分，
/// 插件侧缓存重建全量；前缀不再匹配（上下文被压缩改写、换运行等）或插件
/// 回 `history_miss` 时，回退为一次全量发送并开启新的基准线。
/// 流式增量出口(可缺省):插件每发一个 llm.delta 就回调一次（文本/推理/工具调用分片）。
type DeltaSink<'a> = Option<&'a mut dyn FnMut(LlmDelta) -> Result<()>>;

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

/// 同一插件上可能挂多个命名模型（各自一个 RemoteLlm/HistoryCache）；
/// 基准 id 必须带实例号，否则 SDK 的缓存键会跨模型碰撞。
static NEXT_HISTORY_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// 增量历史的基准线：epoch 单调递增组成基准 id，snapshot 是已发给插件的完整消息。
#[derive(Default)]
struct HistoryLine {
    epoch: u64,
    snapshot: Vec<Message>,
}

impl HistoryLine {
    fn id(&self, namespace: &str) -> String {
        if namespace.is_empty() {
            format!("h{}", self.epoch)
        } else {
            format!("{namespace}:h{}", self.epoch)
        }
    }
}

#[derive(Default)]
struct HistoryCache {
    /// 基准 id 命名空间：llm/context 共用同一 SDK 缓存时不能碰撞
    /// （各自的 epoch 都从 0 开始）。
    namespace: String,
    order: Vec<String>,
    lines: BTreeMap<String, HistoryLine>,
    /// 连接级全局单调计数：基准 id 在整条连接上唯一（并行子运行互不碰撞）。
    next_epoch: u64,
}

impl HistoryCache {
    fn with_namespace(namespace: impl Into<String>) -> Self {
        Self { namespace: namespace.into(), ..Self::default() }
    }

    fn touch(&mut self, run_id: &str) -> &mut HistoryLine {
        // 真实 LRU：命中时将 run_id 移到队尾，避免活跃运行被 FIFO 误逐出。
        if let Some(pos) = self.order.iter().position(|id| id == run_id) {
            let id = self.order.remove(pos);
            self.order.push(id);
        } else {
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

/// 返回 (基准 id, 基准条数, 本次消息条数)；None 表示需要全量发送。
fn history_base(cache: &mut HistoryCache, run_id: &str, messages: &[Message]) -> Option<(String, usize, usize)> {
    let namespace = cache.namespace.clone();
    let line = cache.touch(run_id);
    if line.snapshot.is_empty() || messages.len() < line.snapshot.len() {
        return None;
    }
    if !prefix_match_skipping_head(messages, &line.snapshot) {
        return None;
    }
    Some((line.id(&namespace), line.snapshot.len(), messages.len()))
}

fn history_remember_full(cache: &mut HistoryCache, run_id: &str, messages: &[Message]) -> String {
    let namespace = cache.namespace.clone();
    let line = cache.open_line(run_id);
    line.snapshot = messages.to_vec();
    line.id(&namespace)
}

fn history_remember_suffix(cache: &mut HistoryCache, run_id: &str, messages: &[Message], count: usize) {
    let line = cache.touch(run_id);
    // 头部 system 消息可能被 hook 改写，同步更新第 0 条并仅追加新增后缀（避免每步克隆整段历史）。
    if let (Some(dst), Some(src)) = (line.snapshot.first_mut(), messages.first()) {
        if dst != src {
            *dst = src.clone();
        }
    }
    if line.snapshot.len() == count && messages.len() >= count {
        line.snapshot.extend_from_slice(&messages[count..]);
    } else {
        line.snapshot = messages.to_vec();
    }
}

/// 插件缓存未命中（可能被逐出）：内核全量重发一次并开新基准线。
fn is_history_miss(err: &AgentError) -> bool {
    match err {
        AgentError::Remote(code, _) => code == "history_miss",
        _ => err.to_string().contains("history_miss"),
    }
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
        let instance = NEXT_HISTORY_INSTANCE.fetch_add(1, Ordering::Relaxed);
        let history = Mutex::new(HistoryCache::with_namespace(format!("llm:{label}:{instance}")));
        RemoteLlm { plugin, chain, timeout, label, retries, retry_wait: Duration::from_secs(1), breaker: crate::engine::circuit::CircuitBreaker::new(10, 0.6, Duration::from_secs(30)), history }
    }

    fn base_of(&self, run_id: &str, req: &LlmRequest) -> Option<(String, usize, usize)> {
        let mut cache = self.history.lock().ok()?;
        history_base(&mut cache, run_id, &req.messages)
    }

    fn remember_full(&self, run_id: &str, req: &LlmRequest) -> String {
        if let Ok(mut cache) = self.history.lock() {
            return history_remember_full(&mut cache, run_id, &req.messages);
        }
        "llm:h0".to_string()
    }

    fn remember_suffix(&self, run_id: &str, req: &LlmRequest, count: usize) {
        if let Ok(mut cache) = self.history.lock() {
            history_remember_suffix(&mut cache, run_id, &req.messages, count);
        }
    }

    /// 组装请求 payload。增量时先判定基准再仅序列化新增后缀（不重复序列化全量历史）；
    /// 定义性全量发送同样带 `history_base`（count == messages.len()），插件据此建缓存。
    fn build_payload(&self, run_id: &str, req: &LlmRequest) -> Value {
        if !self.plugin.capabilities.incremental_history {
            return json!({
                "messages": req.messages,
                "tools": req.tools,
                "status_bar": req.status_bar,
                "params": req.params,
                "response_format": req.response_format,
            });
        }
        match self.base_of(run_id, req) {
            Some((id, count, total)) if total > count => {
                self.remember_suffix(run_id, req, count);
                json!({
                    "messages": &req.messages[count..],
                    "tools": req.tools,
                    "status_bar": req.status_bar,
                    "params": req.params,
                    "response_format": req.response_format,
                    "history_base": { "id": id, "count": count },
                })
            }
            _ => {
                let id = self.remember_full(run_id, req);
                json!({
                    "messages": req.messages,
                    "tools": req.tools,
                    "status_bar": req.status_bar,
                    "params": req.params,
                    "response_format": req.response_format,
                    "history_base": { "id": id, "count": req.messages.len(), "defining": true },
                })
            }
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
        let mut sink = |delta: LlmDelta| -> Result<()> {
            if let LlmDelta::Text(text) = delta {
                on_delta(&text)?;
            }
            Ok(())
        };
        self.call_remote(ctx, req, Some(&mut sink))
    }

    fn complete_stream_events(
        &self,
        ctx: &CallCtx,
        req: &LlmRequest,
        on_delta: &mut dyn FnMut(LlmDelta) -> Result<()>,
    ) -> Result<LlmResponse> {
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
        mut on_delta: DeltaSink<'_>,
    ) -> Result<LlmResponse> {
        let outcome = self.execute(ctx, req, self.build_payload(&ctx.run_id, req), &mut on_delta);
        let value = match outcome {
            Ok(v) => v,
            Err(e) if !is_history_miss(&e) => {
                // 降级链:按序尝试,首个成功即返回;全挂则上抛最后一个错误。
                let mut last = e;
                for fb in &self.chain {
                    crate::elog!("[llm] {} failed ({}); falling back to {}", self.label, last, fb.name());
                    match fb.complete(ctx, req) {
                        Ok(resp) => {
                            if let Some(sink) = &mut on_delta {
                                if !resp.message.content.is_empty() {
                                    sink(LlmDelta::Text(resp.message.content.clone()))?;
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
                    "status_bar": req.status_bar,
                    "params": req.params,
                    "response_format": req.response_format,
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
        on_delta: &mut DeltaSink<'_>,
    ) -> Result<Value> {
        if !self.breaker.allow() {
            return Err(AgentError::Pipeline(format!("{} circuit breaker open", self.label)));
        }
        let mut payload_opt = Some(payload);
        let mut last_err = None;
        for attempt in 0..=self.retries {
            if attempt > 0 {
                let wait = self.retry_wait.mul_f64(2f64.powi(attempt as i32 - 1));
                eprintln!("[llm] {} attempt {} failed, retrying in {:?}", self.label, attempt, wait);
                std::thread::sleep(wait);
            }
            // 最后一次尝试（含 retries==0 的常见路径）直接 move payload，避免整包克隆。
            let p = if attempt < self.retries {
                payload_opt.as_ref().cloned().unwrap_or(Value::Null)
            } else {
                payload_opt.take().unwrap_or(Value::Null)
            };
            let result = match on_delta {
                Some(sink) => {
                    let mut on_payload = |v: &Value| -> Result<()> {
                        if let Some(tc) = v.get("tool_call") {
                            let delta: ToolCallDelta = serde_json::from_value(tc.clone())?;
                            return sink(LlmDelta::ToolCall(delta));
                        }
                        if let Some(reasoning) = v.get("reasoning").and_then(Value::as_str) {
                            if !reasoning.is_empty() {
                                return sink(LlmDelta::Reasoning(reasoning.to_string()));
                            }
                        }
                        let text = v.get("text").and_then(Value::as_str).unwrap_or("");
                        if !text.is_empty() { sink(LlmDelta::Text(text.to_string()))?; }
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
                Err(e) if is_history_miss(&e) => return Err(e),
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
    breaker: crate::engine::circuit::CircuitBreaker,
    spec: ToolSpec,
}

impl RemoteTool {
    pub fn new(plugin: Arc<PluginConn>, spec: ToolSpec) -> Self {
        RemoteTool { plugin, spec, breaker: slot_breaker("RemoteTool") }
    }
}

impl Tool for RemoteTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn manages_timeout(&self) -> bool {
        true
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
        let value = guarded(&self.breaker, "tools.invoke", || self.plugin.call_timeout("tools", "invoke", &ctx.trace_id, payload, timeout))?;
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
    breaker: crate::engine::circuit::CircuitBreaker,
    timeout: Duration,
}

impl RemotePermission {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemotePermission { plugin, timeout: Duration::from_millis(2000), breaker: slot_breaker("RemotePermission") }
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
        let outcome = guarded(&self.breaker, "permission.check", || self.plugin.call_timeout("permission", "check", &ctx.trace_id, payload, self.timeout));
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
    breaker: crate::engine::circuit::CircuitBreaker,
    timeout: Duration,
}

impl RemoteHook {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemoteHook { plugin, timeout: Duration::from_millis(2000), breaker: slot_breaker("RemoteHook") }
    }

    /// 改写请求的合并语义:只替换插件实际返回的字段(messages/tools/status_bar),
    /// 未返回的字段保留原值。整体 `from_value::<LlmRequest>` 会把缺省字段清空——
    /// 插件只回 `{"messages": ...}` 时 tools 会变空、模型拿不到工具清单(历史缺陷)。
    /// 插件显式回 `"tools": []` 仍可清空工具(那是意图,不是遗漏)。
    fn merge_rewrite(v: &Value, base: &LlmRequest) -> LlmRequest {
        let mut out = base.clone();
        if let Some(messages) = v.get("messages") {
            if let Ok(m) = serde_json::from_value::<Vec<crate::contracts::Message>>(messages.clone()) {
                out.messages = m;
            }
        }
        if let Some(tools) = v.get("tools") {
            if let Ok(t) = serde_json::from_value::<Vec<crate::contracts::ToolSpec>>(tools.clone()) {
                out.tools = t;
            }
        }
        if let Some(sb) = v.get("status_bar") {
            if let Ok(parsed) = serde_json::from_value::<Option<String>>(sb.clone()) {
                out.status_bar = parsed;
            }
        }
        if let Some(params) = v.get("params") {
            if let Ok(parsed) = serde_json::from_value::<Option<ModelParams>>(params.clone()) {
                out.params = parsed;
            }
        }
        if let Some(format) = v.get("response_format") {
            if let Ok(parsed) = serde_json::from_value::<Option<ResponseFormat>>(format.clone()) {
                out.response_format = parsed;
            }
        }
        out
    }
}

impl crate::contracts::Hook for RemoteHook {
    fn name(&self) -> &str {
        "remote-hook"
    }

    fn before_run(&self, ctx: &crate::contracts::CallCtx, input: &str) -> Result<()> {
        let payload = json!({ "event": "run", "phase": "before", "input": input, "run_id": ctx.run_id });
        match guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_run", &ctx.trace_id, payload, self.timeout)) {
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
        let answer = state.answer.as_deref().unwrap_or("");
        let payload = json!({ "event": "run", "phase": "after", "run_id": state.run_id,
            "status": format!("{:?}", state.status), "steps": state.steps,
            "answer_preview": crate::engine::preview(answer, 120) });
        let _ = guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_run", &ctx.trace_id, payload, self.timeout));
    }

    fn before_llm(&self, ctx: &crate::contracts::CallCtx, req: &LlmRequest) -> Result<Option<LlmRequest>> {
        let payload = json!({ "event": "llm", "phase": "before",
            "run_id": ctx.run_id,
            "messages": req.messages, "tools": req.tools,
            "params": req.params, "response_format": req.response_format });
        match guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_llm", &ctx.trace_id, payload, self.timeout)) {
            Ok(v) => {
                if v.get("intercept").is_some() {
                    return Err(AgentError::Tool(v.get("intercept").and_then(Value::as_str).unwrap_or("intercepted").to_string()));
                }
                // hook 可返回改写后的请求(任一请求字段即视为改写,按字段合并)
                if v.get("messages").is_some() || v.get("tools").is_some() || v.get("status_bar").is_some()
                    || v.get("params").is_some() || v.get("response_format").is_some() {
                    return Ok(Some(Self::merge_rewrite(&v, req)));
                }
                Ok(None)
            }
            Err(_) => Ok(None),  // fail-open:hook 故障不改写
        }
    }

    fn after_llm(&self, ctx: &crate::contracts::CallCtx, _req: &LlmRequest, resp: &LlmResponse) {
        let payload = json!({ "event": "llm", "phase": "after", "run_id": ctx.run_id,
            "response_preview": crate::engine::preview(&resp.message.content, 120),
            "tool_calls": resp.message.tool_calls.len() });
        let _ = guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_llm", &ctx.trace_id, payload, self.timeout));
    }

    fn before_tool(&self, ctx: &crate::contracts::CallCtx, call: &crate::contracts::ToolCall) -> Result<()> {
        let payload = json!({
            "phase": "before",
            "tool": call.name,
            "arguments": call.arguments,
            "call_id": call.id,
            "run_id": ctx.run_id,
        });
        match guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_tool", &ctx.trace_id, payload, self.timeout)) {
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
            "content_preview": crate::engine::preview(&result.content, 200),
            "is_error": result.is_error,
        });
        let _ = guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_tool", &ctx.trace_id, payload, self.timeout));
    }

    /// 上下文级挂点:转发组装后的完整请求;插件回 `{"messages": [...]}` 即整体替换,
    /// `{"intercept": "reason"}` 即拦截本次模型调用(fail-closed 路径,与本地 hook 一致);
    /// 传输故障 fail-open(用原文继续)。
    fn on_context(&self, ctx: &crate::contracts::CallCtx, req: &mut LlmRequest) -> Result<()> {
        let payload = json!({
            "event": "context", "phase": "before", "run_id": ctx.run_id,
            "messages": req.messages, "tools": req.tools, "status_bar": req.status_bar,
            "params": req.params, "response_format": req.response_format,
        });
        match guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_context", &ctx.trace_id, payload, self.timeout)) {
            Ok(v) => {
                if v.get("intercept").is_some() {
                    return Err(AgentError::Tool(
                        v.get("intercept").and_then(Value::as_str).unwrap_or("intercepted by hook").to_string(),
                    ));
                }
                if v.get("messages").is_some() || v.get("tools").is_some() || v.get("status_bar").is_some()
                    || v.get("params").is_some() || v.get("response_format").is_some() {
                    *req = Self::merge_rewrite(&v, req);
                }
                Ok(())
            }
            Err(_) => Ok(()), // fail-open:观测/改写故障不阻断主流程
        }
    }

    /// 记忆写入挂点:三条写入路径(model/engine/experience)都经此;插件回
    /// `{"intercept": "reason"}` 即拒绝本次写入。传输故障 fail-open(放行)。
    fn on_memory_write(&self, ctx: &crate::contracts::CallCtx, source: crate::contracts::MemorySource, key: &str, value: &str) -> Result<()> {
        let source = match source {
            crate::contracts::MemorySource::Model => "model",
            crate::contracts::MemorySource::Engine => "engine",
            crate::contracts::MemorySource::Experience => "experience",
        };
        let payload = json!({
            "event": "memory", "phase": "write", "source": source,
            "key": key, "value": value, "run_id": ctx.run_id,
        });
        match guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_memory_write", &ctx.trace_id, payload, self.timeout)) {
            Ok(v) => {
                if v.get("intercept").is_some() {
                    return Err(AgentError::Tool(
                        v.get("intercept").and_then(Value::as_str).unwrap_or("memory write rejected").to_string(),
                    ));
                }
                Ok(())
            }
            Err(_) => Ok(()), // fail-open
        }
    }

    /// 记忆读取挂点:召回结果出站前过插件;回 `{"results": [...]}` 即整体替换(脱敏/租户过滤)。
    fn on_memory_read(&self, ctx: &crate::contracts::CallCtx, query: &str, results: &mut Vec<String>) {
        let payload = json!({
            "event": "memory", "phase": "read", "query": query,
            "results": results, "run_id": ctx.run_id,
        });
        if let Ok(v) = guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_memory_read", &ctx.trace_id, payload, self.timeout)) {
            if let Some(arr) = v.get("results").and_then(Value::as_array) {
                *results = arr.iter().filter_map(|x| x.as_str().map(String::from)).collect();
            }
        }
    }

    fn on_suspend(&self, ctx: &crate::contracts::CallCtx, reason: &str) {
        let payload = json!({ "event": "suspension", "phase": "suspend", "reason": reason, "run_id": ctx.run_id });
        let _ = guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_suspend", &ctx.trace_id, payload, self.timeout));
    }

    fn on_resume(&self, ctx: &crate::contracts::CallCtx, approved: bool) {
        let payload = json!({ "event": "suspension", "phase": "resume", "approved": approved, "run_id": ctx.run_id });
        let _ = guarded(&self.breaker, "hooks", || self.plugin.call_timeout("hooks", "on_resume", &ctx.trace_id, payload, self.timeout));
    }
}

// ================================================================ 槽位扩展代理:context/planner/tracer/evals/memory/sandbox

/// 各槽位代理的调用超时。context 是每步热路径(5s);tracer 纯观测(1s);
/// sandbox 对齐本地默认超时(30s,含插件侧排队)。
/// 非 LLM 槽位的弹性门：熔断打开 → 快速失败（fail-open 槽位由调用方降级内置，
/// fail-closed 槽位由调用方拒绝）；成功/失败分别记入滑动窗口。
fn guarded<T>(
    breaker: &crate::engine::circuit::CircuitBreaker,
    label: &str,
    f: impl FnOnce() -> crate::error::Result<T>,
) -> crate::error::Result<T> {
    if !breaker.allow() {
        return Err(crate::error::AgentError::Pipeline(format!("{label}: circuit breaker open")));
    }
    match f() {
        Ok(v) => {
            breaker.record(true);
            Ok(v)
        }
        Err(e) => {
            breaker.record(false);
            Err(e)
        }
    }
}

/// 非 LLM 槽位统一熔断参数：窗口 8 次、失败率 ≥75% 打开、冷却 5 秒。
fn slot_breaker(label: &str) -> crate::engine::circuit::CircuitBreaker {
    let _ = label;
    crate::engine::circuit::CircuitBreaker::new(8, 0.75, std::time::Duration::from_secs(5))
}

pub const CONTEXT_TIMEOUT: Duration = Duration::from_millis(5_000);
pub const PLANNER_TIMEOUT: Duration = Duration::from_millis(10_000);
pub const TRACER_TIMEOUT: Duration = Duration::from_millis(1_000);
pub const EVALS_TIMEOUT: Duration = Duration::from_millis(2_000);
pub const MEMORY_TIMEOUT: Duration = Duration::from_millis(2_000);
pub const SANDBOX_TIMEOUT: Duration = Duration::from_millis(30_000);
pub const STATE_TIMEOUT: Duration = Duration::from_millis(5_000);
/// 远端检查点单份大小上限(帧上限 16MiB 的一半):长会话的整状态检查点很容易超过,
/// 超限 fail-closed 并提示切换内置后端——静默截断检查点等于损坏恢复能力。
pub const REMOTE_STATE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 上下文组装代理。
///
/// 失败语义按清单声明分流：
/// - `fallback: builtin`（默认）→ **fail-open**，回退到清单选择的内置组装器
///   （simple/layered/budget——不是写死的 budget），每次降级打日志；
/// - `required: true` → **fail-closed**，传输失败按 Err 上抛（组装是每步热路径，
///   required 扩展静默降级会让强语义形同虚设）。
///
/// 响应的 `dropped: [Message]`（被窗口丢弃的原文）会透传回内核——溢盘为引用、
/// 模型按需取回的保全机制对远端组装器同样生效。实现 [`TaskAwareAssembler`]：
/// `task_query` 随请求下发，任务相关性压缩对扩展可用。
pub struct RemoteContextAssembler {
    plugin: Arc<PluginConn>,
    required: bool,
    fallback: Arc<dyn crate::contracts::ContextAssembler>,
    breaker: crate::engine::circuit::CircuitBreaker,
    /// 增量历史按 run_id 分槽；命名空间 `ctx` 与 llm 的基准 id 隔离——
    /// 同一 SDK 缓存里 `ctx:h1` 与 `llm:h1` 不会互相覆盖。
    history: Mutex<HistoryCache>,
}

fn empty_ctx() -> CallCtx {
    CallCtx {
        session_id: String::new(),
        run_id: String::new(),
        call_id: String::new(),
        trace_id: String::new(),
        roles: vec![],
    }
}

fn context_base_payload(
    system: Option<&str>,
    history: &[crate::contracts::Message],
    memory_notes: &[String],
    budget_chars: usize,
    task_query: Option<&str>,
) -> Value {
    let mut payload = json!({
        "system": system,
        "messages": history,
        "memory_notes": memory_notes,
        "budget_chars": budget_chars,
    });
    if let Some(q) = task_query {
        payload["task_query"] = json!(q);
    }
    payload
}

impl RemoteContextAssembler {
    pub fn with_fallback(
        plugin: Arc<PluginConn>,
        required: bool,
        fallback: Arc<dyn crate::contracts::ContextAssembler>,
    ) -> Self {
        RemoteContextAssembler {
            plugin,
            required,
            fallback,
            breaker: slot_breaker("RemoteContextAssembler"),
            history: Mutex::new(HistoryCache::with_namespace("ctx")),
        }
    }

    /// 增量 payload：首步定义性全量；追加式历史先判基准再仅序列化新增后缀。
    /// `run_id` 为空（直接调用 `assemble` 的旧路径）时不做增量，保持原语义。
    fn build_payload(
        &self,
        run_id: &str,
        system: Option<&str>,
        history: &[crate::contracts::Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: Option<&str>,
    ) -> Value {
        if run_id.is_empty() || !self.plugin.capabilities.incremental_history {
            return context_base_payload(system, history, memory_notes, budget_chars, task_query);
        }
        let Ok(mut cache) = self.history.lock() else {
            return context_base_payload(system, history, memory_notes, budget_chars, task_query);
        };
        match history_base(&mut cache, run_id, history) {
            Some((id, count, total)) if total > count => {
                history_remember_suffix(&mut cache, run_id, history, count);
                let mut payload = context_base_payload(
                    system,
                    &history[count..],
                    memory_notes,
                    budget_chars,
                    task_query,
                );
                payload["history_base"] = json!({ "id": id, "count": count });
                payload
            }
            _ => {
                let id = history_remember_full(&mut cache, run_id, history);
                let mut payload =
                    context_base_payload(system, history, memory_notes, budget_chars, task_query);
                payload["history_base"] =
                    json!({ "id": id, "count": history.len(), "defining": true });
                payload
            }
        }
    }

    /// 插件回 `history_miss` 后的全量重发：开新基准线，消息全量。
    fn full_payload(
        &self,
        run_id: &str,
        system: Option<&str>,
        history: &[crate::contracts::Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: Option<&str>,
    ) -> Value {
        let mut payload = context_base_payload(system, history, memory_notes, budget_chars, task_query);
        if run_id.is_empty() || !self.plugin.capabilities.incremental_history {
            return payload;
        }
        if let Ok(mut cache) = self.history.lock() {
            let id = history_remember_full(&mut cache, run_id, history);
            payload["history_base"] = json!({ "id": id, "count": history.len(), "defining": true });
        }
        payload
    }

    fn call_once(&self, trace_id: &str, payload: Value) -> crate::error::Result<crate::contracts::Assembled> {
        let v = guarded(&self.breaker, "context.assemble", || {
            self.plugin.call_timeout("context", "assemble", trace_id, payload, CONTEXT_TIMEOUT)
        })?;
        let Ok(messages) =
            serde_json::from_value::<Vec<crate::contracts::Message>>(v.get("messages").cloned().unwrap_or(Value::Null))
        else {
            return Err(AgentError::Pipeline("context plugin response has no messages array".to_string()));
        };
        let dropped = v
            .get("dropped")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|m| serde_json::from_value::<crate::contracts::Message>(m.clone()).ok()).collect())
            .unwrap_or_default();
        Ok(crate::contracts::Assembled {
            messages,
            trimmed_tool_results: v.get("trimmed_tool_results").and_then(Value::as_u64).unwrap_or(0) as usize,
            dropped_messages: v.get("dropped_messages").and_then(Value::as_u64).unwrap_or(0) as usize,
            dropped,
            pruned_noise: v.get("pruned_noise").and_then(Value::as_u64).unwrap_or(0) as usize,
            summarized: v.get("summarized").and_then(Value::as_u64).unwrap_or(0) as usize,
        })
    }

    fn call(
        &self,
        ctx: &CallCtx,
        system: Option<&str>,
        history: &[crate::contracts::Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: Option<&str>,
    ) -> crate::error::Result<crate::contracts::Assembled> {
        let payload = self.build_payload(&ctx.run_id, system, history, memory_notes, budget_chars, task_query);
        match self.call_once(&ctx.trace_id, payload) {
            Err(e) if is_history_miss(&e) => {
                crate::elog!("[context] {} history base missed ({e}); resending full history", self.plugin.name);
                let full = self.full_payload(&ctx.run_id, system, history, memory_notes, budget_chars, task_query);
                self.call_once(&ctx.trace_id, full)
            }
            other => other,
        }
    }

    fn assemble_inner(
        &self,
        ctx: &CallCtx,
        system: Option<&str>,
        history: &[crate::contracts::Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: Option<&str>,
    ) -> crate::error::Result<crate::contracts::Assembled> {
        match self.call(ctx, system, history, memory_notes, budget_chars, task_query) {
            Ok(a) => Ok(a),
            Err(e) if self.required => Err(AgentError::Pipeline(format!("context plugin (required) failed: {e}"))),
            Err(e) => {
                crate::elog!("[registry] context plugin unavailable ({e}); falling back to manifest builtin assembler");
                self.fallback.assemble_with_ctx(ctx, system, history, memory_notes, budget_chars)
            }
        }
    }
}

impl crate::contracts::ContextAssembler for RemoteContextAssembler {
    fn assemble(
        &self,
        system: Option<&str>,
        history: &[crate::contracts::Message],
        memory_notes: &[String],
        budget_chars: usize,
    ) -> crate::error::Result<crate::contracts::Assembled> {
        self.assemble_inner(&empty_ctx(), system, history, memory_notes, budget_chars, None)
    }

    fn assemble_with_ctx(
        &self,
        ctx: &CallCtx,
        system: Option<&str>,
        history: &[crate::contracts::Message],
        memory_notes: &[String],
        budget_chars: usize,
    ) -> crate::error::Result<crate::contracts::Assembled> {
        self.assemble_inner(ctx, system, history, memory_notes, budget_chars, None)
    }
}

impl crate::contracts::TaskAwareAssembler for RemoteContextAssembler {
    fn assemble_for_task(
        &self,
        system: Option<&str>,
        history: &[crate::contracts::Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: &str,
    ) -> crate::error::Result<crate::contracts::Assembled> {
        self.assemble_inner(&empty_ctx(), system, history, memory_notes, budget_chars, Some(task_query))
    }

    fn assemble_for_task_with_ctx(
        &self,
        ctx: &CallCtx,
        system: Option<&str>,
        history: &[crate::contracts::Message],
        memory_notes: &[String],
        budget_chars: usize,
        task_query: &str,
    ) -> crate::error::Result<crate::contracts::Assembled> {
        self.assemble_inner(ctx, system, history, memory_notes, budget_chars, Some(task_query))
    }
}

/// 规划代理:请求 { goal },响应 { steps: [string] }。错误按契约上抛(规划失败 → run 失败,
/// 扩展作者须自行降级或返回单步)。
pub struct RemotePlanner {
    plugin: Arc<PluginConn>,
    breaker: crate::engine::circuit::CircuitBreaker,
}

impl RemotePlanner {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemotePlanner { plugin, breaker: slot_breaker("RemotePlanner") }
    }
}

impl crate::contracts::Planner for RemotePlanner {
    fn plan(&self, goal: &str) -> crate::error::Result<Vec<String>> {
        let v = guarded(&self.breaker, "planner.plan", || self.plugin.call_timeout("planner", "plan", "", json!({ "goal": goal }), PLANNER_TIMEOUT))?;
        Ok(v.get("steps")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
            .unwrap_or_default())
    }
}

/// 追踪代理：纯观测、fail-open，但**不再同步阻塞主循环**。
///
/// `span` 只把 (trace_id, payload) 投递到有界队列；独立线程串行调用插件。
/// 队列满时丢最新并累加 `agent_kit_tracer_dropped_total`，绝不让慢观测插件
/// 拖慢模型/工具执行。队列长度 `AGENT_KIT_TRACER_QUEUE`（缺省 1024，
/// 1..65536；0/非法值按缺省）。
pub struct RemoteTracer {
    tx: SyncSender<TracerFrame>,
    dropped: Arc<AtomicU64>,
    metrics: Arc<crate::engine::metrics::Metrics>,
}

struct TracerFrame {
    trace_id: String,
    payload: Value,
}

fn tracer_queue_size() -> usize {
    std::env::var("AGENT_KIT_TRACER_QUEUE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(1024)
        .min(65_536)
}

impl RemoteTracer {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        Self::with_queue_size(plugin, tracer_queue_size())
    }

    /// 测试/嵌入用：显式队列长度（clamp 1..65536）。
    pub fn with_queue_size(plugin: Arc<PluginConn>, queue: usize) -> Self {
        let metrics = crate::engine::metrics::shared_metrics();
        let (tx, rx) = sync_channel::<TracerFrame>(queue.clamp(1, 65_536));
        let dropped = Arc::new(AtomicU64::new(0));
        std::thread::Builder::new()
            .name("tracer-exporter".into())
            .spawn(move || {
                let breaker = slot_breaker("RemoteTracer");
                while let Ok(frame) = rx.recv() {
                    let _ = guarded(&breaker, "tracer.span", || {
                        plugin.call_timeout("tracer", "span", &frame.trace_id, frame.payload, TRACER_TIMEOUT)
                    });
                }
            })
            .ok();
        RemoteTracer { tx, dropped, metrics }
    }

    /// 因队列满被丢弃的 span 数（进程级指标同 `agent_kit_tracer_dropped_total`）。
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::SeqCst)
    }
}

impl crate::contracts::Tracer for RemoteTracer {
    fn span(&self, ctx: &crate::contracts::CallCtx, name: &str, detail: &str) {
        let frame = TracerFrame {
            trace_id: ctx.trace_id.clone(),
            payload: json!({ "name": name, "detail": detail, "run_id": ctx.run_id }),
        };
        match self.tx.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                let n = self.dropped.fetch_add(1, Ordering::SeqCst) + 1;
                self.metrics.tracer_dropped_total.fetch_add(1, Ordering::Relaxed);
                if n == 1 {
                    eprintln!("[tracer] async queue full; dropping newer spans (count={n})");
                }
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// 评测代理:**fail-closed**——无法判分即失败(评测器挂了还给 PASS 等于没有评测)。
pub struct RemoteEvaluator {
    plugin: Arc<PluginConn>,
    breaker: crate::engine::circuit::CircuitBreaker,
}

impl RemoteEvaluator {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemoteEvaluator { plugin, breaker: slot_breaker("RemoteEvaluator") }
    }
}

impl crate::contracts::Evaluator for RemoteEvaluator {
    fn evaluate(&self, expected: &str, actual: &str) -> crate::contracts::EvalReport {
        let payload = json!({ "expected": expected, "actual": actual });
        match guarded(&self.breaker, "evals.evaluate", || self.plugin.call_timeout("evals", "evaluate", "", payload, EVALS_TIMEOUT)) {
            Ok(v) => crate::contracts::EvalReport {
                passed: v.get("passed").and_then(Value::as_bool).unwrap_or(false),
                detail: v
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("evals plugin returned no detail")
                    .to_string(),
            },
            Err(e) => crate::contracts::EvalReport { passed: false, detail: format!("evals plugin unavailable: {e}") },
        }
    }
}

/// 记忆代理:remember/recall 按契约透传错误——引擎的自动记忆路径会把错误上抛,
/// 扩展作者须保证可用性(run 结束时写入失败会使该 run 以 Failed 收场)。
pub struct RemoteMemoryStore {
    plugin: Arc<PluginConn>,
    breaker: crate::engine::circuit::CircuitBreaker,
}

impl RemoteMemoryStore {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemoteMemoryStore { plugin, breaker: slot_breaker("RemoteMemoryStore") }
    }
}

impl crate::contracts::MemoryStore for RemoteMemoryStore {
    fn remember(&self, key: &str, value: &str) -> crate::error::Result<()> {
        guarded(&self.breaker, "memory.remember", || {
            self.plugin
                .call_timeout("memory", "remember", "", json!({ "key": key, "value": value }), MEMORY_TIMEOUT)
        })?;
        Ok(())
    }

    fn recall(&self, query: &str) -> crate::error::Result<Vec<String>> {
        let v = guarded(&self.breaker, "memory", || self.plugin.call_timeout("memory", "recall", "", json!({ "query": query }), MEMORY_TIMEOUT))?;
        Ok(v.get("notes")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
            .unwrap_or_default())
    }
}

/// 沙箱代理:exec 转发 { command },响应 { stdout, stderr, exit_code }。
/// 超时/输出上限由插件侧负责(内核只管管线超时)。
pub struct RemoteSandbox {
    plugin: Arc<PluginConn>,
    breaker: crate::engine::circuit::CircuitBreaker,
}

impl RemoteSandbox {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemoteSandbox { plugin, breaker: slot_breaker("RemoteSandbox") }
    }
}

impl crate::contracts::Sandbox for RemoteSandbox {
    fn exec(&self, command: &str) -> crate::error::Result<crate::contracts::ExecOutput> {
        let v = guarded(&self.breaker, "sandbox.exec", || self.plugin.call_timeout("sandbox", "exec", "", json!({ "command": command }), SANDBOX_TIMEOUT))?;
        Ok(crate::contracts::ExecOutput {
            stdout: v.get("stdout").and_then(Value::as_str).unwrap_or("").to_string(),
            stderr: v.get("stderr").and_then(Value::as_str).unwrap_or("").to_string(),
            exit_code: v.get("exit_code").and_then(Value::as_i64).unwrap_or(-1) as i32,
        })
    }
}

/// 状态存储代理:检查点/草稿区转发。**错误透传**——检查点保存失败会使该 run 以
/// Failed 收场(fail-closed),扩展作者须保证可用性。事件流持久化仅 sqlite 内置后端提供;
/// `attribute`/`inspect` 读本地 sqlite,远端后端无本地事件可查(本地 sqlite 仅存事件流
/// 与 blob 引用日志)。blob GC:远端模式依据引用日志 + TTL(AGENT_KIT_BLOB_TTL_MS,
/// 缺省 7 天)回收溢盘文件——检查点本身在插件侧,由插件负责其自身 GC。
pub struct RemoteStateStore {
    plugin: Arc<PluginConn>,
    breaker: crate::engine::circuit::CircuitBreaker,
}

impl RemoteStateStore {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemoteStateStore { plugin, breaker: slot_breaker("RemoteStateStore") }
    }
}

impl crate::contracts::StateStore for RemoteStateStore {
    fn save_run(&self, state: &crate::contracts::RunState) -> crate::error::Result<()> {
        let body = serde_json::to_vec(state)?;
        if body.len() > REMOTE_STATE_MAX_BYTES {
            return Err(crate::error::AgentError::Storage(format!(
                "remote state_store: checkpoint is {} bytes, cap is {REMOTE_STATE_MAX_BYTES}; use the sqlite/file builtin for long sessions",
                body.len()
            )));
        }
        guarded(&self.breaker, "state_store.save_run", || {
            self.plugin
                .call_timeout("state_store", "save_run", "", json!({ "state": state }), STATE_TIMEOUT)
        })?;
        Ok(())
    }

    fn load_run(&self, run_id: &str) -> crate::error::Result<Option<crate::contracts::RunState>> {
        let v = guarded(&self.breaker, "state_store.load_run", || {
            self.plugin
                .call_timeout("state_store", "load_run", "", json!({ "run_id": run_id }), STATE_TIMEOUT)
        })?;
        match v.get("state") {
            None | Some(Value::Null) => Ok(None),
            Some(s) => Ok(Some(serde_json::from_value::<crate::contracts::RunState>(s.clone())?)),
        }
    }

    fn save_scratch(&self, session_id: &str, scratch: &std::collections::BTreeMap<String, Value>) -> crate::error::Result<()> {
        guarded(&self.breaker, "state_store.save_scratch", || {
            self.plugin.call_timeout(
                "state_store",
                "save_scratch",
                "",
                json!({ "session_id": session_id, "scratch": scratch }),
                STATE_TIMEOUT,
            )
        })?;
        Ok(())
    }

    fn load_scratch(&self, session_id: &str) -> crate::error::Result<std::collections::BTreeMap<String, Value>> {
        let v = guarded(&self.breaker, "state_store.load_scratch", || {
            self.plugin.call_timeout(
                "state_store",
                "load_scratch",
                "",
                json!({ "session_id": session_id }),
                STATE_TIMEOUT,
            )
        })?;
        Ok(v.get("scratch")
            .and_then(Value::as_object)
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default())
    }
}

/// Guardrail 代理（fail-closed）：插件超时/断路/返回未知 verdict 都按拒绝处理。
pub struct RemoteGuardrail {
    plugin: Arc<PluginConn>,
    name: String,
    breaker: crate::engine::circuit::CircuitBreaker,
    timeout: Duration,
}

impl RemoteGuardrail {
    pub fn new(plugin: Arc<PluginConn>) -> Self {
        RemoteGuardrail {
            name: plugin.name.clone(),
            plugin,
            breaker: slot_breaker("RemoteGuardrail"),
            timeout: Duration::from_millis(2000),
        }
    }
}

impl crate::contracts::Guardrail for RemoteGuardrail {
    fn name(&self) -> &str {
        &self.name
    }

    fn check(
        &self,
        ctx: &CallCtx,
        stage: crate::contracts::GuardrailStage,
        payload: &Value,
    ) -> Result<crate::contracts::GuardrailVerdict> {
        let body = json!({ "stage": stage, "payload": payload, "run_id": ctx.run_id });
        let resp = guarded(&self.breaker, "guardrails", || {
            self.plugin.call_timeout("guardrails", "check", &ctx.trace_id, body, self.timeout)
        })
        .map_err(|e| AgentError::Guardrail(format!("remote guardrail '{}' unavailable (fail-closed): {e}", self.name)))?;
        match resp.get("verdict").and_then(Value::as_str) {
            Some("allow") => Ok(crate::contracts::GuardrailVerdict::Allow),
            Some("block") => {
                let reason = resp.get("reason").and_then(Value::as_str).unwrap_or("blocked by remote guardrail");
                Ok(crate::contracts::GuardrailVerdict::Block { reason: reason.to_string() })
            }
            other => Err(AgentError::Guardrail(format!(
                "remote guardrail '{}' returned unknown verdict {other:?} (fail-closed)",
                self.name
            ))),
        }
    }
}
