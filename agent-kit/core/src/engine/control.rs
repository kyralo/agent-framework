//! 控制连接的可恢复会话：连接句柄、请求幂等表与结果缓存。
//!
//! 目标：控制连接闪断时，已接收的 `agent.run` / `agent.resume` 不重复启动，
//! 运行结束后结果可被重连的客户端取回。协议层只承诺：
//!
//! - 未确认请求 **at-most-once**：同一 `Envelope.id` + 相同 payload 只会启动一次；
//! - 重放请求 **at-least-once + 幂等**：客户端重发同一请求 id，内核返回同一结果。
//!
//! 开关：只有 hello 带 `session_id` 的客户端才进入可恢复模式；旧客户端断开仍按
//! 原语义立即退出基座（向后兼容）。

use std::collections::{HashMap, VecDeque};
use std::hash::Hasher;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::contracts::Frontend;
use crate::engine::registry::assemble::Runtime;
use crate::engine::registry::manifest::Manifest;
use crate::engine::transport::{Envelope, PipelineServer};
use crate::error::{AgentError, Result};

/// 请求表上限。只淘汰**已完成**的条目；正在运行的条目不淘汰（保护 in-flight 幂等）。
const MAX_TRACKED_REQUESTS: usize = 256;
/// 重复请求等待结果的硬上限。真正的运行时限由 run_timeout_ms 约束；这里只是
/// 防止控制线程永久阻塞（进程退出会回收）。
const WAIT_REQUEST_TIMEOUT: Duration = Duration::from_secs(3600);
/// 控制会话断开后的宽限期默认值；`serve` 模式可用 AGENT_KIT_CONTROL_GRACE_MS 覆盖。
pub const DEFAULT_CONTROL_GRACE: Duration = Duration::from_secs(30);

/// 控制连接的共享写端：请求响应与实时事件帧都经它写出，锁保证帧不交错。
/// 拆分成功（普通 TCP / Unix TLS）时只用写端，读端给控制循环——run 线程
/// 并发写回不必与读循环抢锁；无法拆分（Boxed/非 Unix TLS）时退回共享 `Conn`。
#[derive(Clone)]
pub enum SharedWriter {
    Conn(Arc<Mutex<crate::engine::transport::tls::Conn>>),
    Split(Arc<Mutex<Box<dyn Write + Send>>>),
}

impl SharedWriter {
    pub fn split(writer: Box<dyn Write + Send>) -> Self {
        SharedWriter::Split(Arc::new(Mutex::new(writer)))
    }

    pub fn send(&self, env: &Envelope) -> Result<()> {
        match self {
            SharedWriter::Conn(conn) => {
                let mut w = conn.lock().map_err(|_| AgentError::Pipeline("writer poisoned".to_string()))?;
                crate::engine::transport::codec::write_frame(&mut *w, env)
            }
            SharedWriter::Split(writer) => {
                let mut w = writer.lock().map_err(|_| AgentError::Pipeline("writer poisoned".to_string()))?;
                crate::engine::transport::codec::write_frame(&mut **w, env)
            }
        }
    }
}

/// 同一请求 id 的再次到达：payload 相同则复用，不同则拒绝（防止 id 碰撞造成串结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeginRequest {
    New,
    Existing,
    Conflict,
    Full,
}

struct RequestEntry {
    payload_hash: u64,
    /// 完成后的完整响应（含 events/resume_token）；None 表示仍在运行。
    response: Option<Envelope>,
    run_id: Option<String>,
}

#[derive(Default)]
struct RequestTable {
    entries: HashMap<String, RequestEntry>,
    /// 插入顺序，用于淘汰最老的已完成条目。
    order: VecDeque<String>,
}

impl RequestTable {
    fn evict_one_completed(&mut self) -> bool {
        let pos = self.order.iter().position(|id| {
            self.entries.get(id).map(|e| e.response.is_some()).unwrap_or(false)
        });
        if let Some(pos) = pos {
            if let Some(id) = self.order.remove(pos) {
                self.entries.remove(&id);
            }
            true
        } else {
            false
        }
    }
}

/// 控制会话的读写句柄 + 请求幂等表。可跨控制连接复用（重连后换 writer 即可）。
pub struct ControlLink {
    /// `(代次, 当前写端)`。代次用于防止旧连接的 unbind 清掉新连接的 writer。
    writer: RwLock<Option<(u64, SharedWriter)>>,
    generation: AtomicU64,
    requests: Mutex<RequestTable>,
    cv: Condvar,
}

impl Default for ControlLink {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlLink {
    pub fn new() -> Self {
        Self {
            writer: RwLock::new(None),
            generation: AtomicU64::new(0),
            requests: Mutex::new(RequestTable::default()),
            cv: Condvar::new(),
        }
    }

    /// 绑定一条新控制连接的写端，返回代次。旧连接随后 unbind 不会影响新连接。
    pub fn bind(&self, writer: SharedWriter) -> u64 {
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut w) = self.writer.write() {
            *w = Some((gen, writer));
        }
        gen
    }

    pub fn unbind(&self, generation: u64) {
        if let Ok(mut w) = self.writer.write() {
            if w.as_ref().map(|(g, _)| *g) == Some(generation) {
                *w = None;
            }
        }
    }

    pub fn has_writer(&self) -> bool {
        self.writer.read().map(|w| w.is_some()).unwrap_or(false)
    }

    fn current(&self) -> Option<(u64, SharedWriter)> {
        self.writer.read().ok().and_then(|w| w.clone())
    }

    /// 发一帧到当前控制连接。写失败时解除绑定（不杀 run），结果仍留在缓存里。
    pub fn send(&self, env: &Envelope) -> Result<()> {
        let Some((gen, writer)) = self.current() else {
            return Err(AgentError::Pipeline("control connection is not attached".to_string()));
        };
        match writer.send(env) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.unbind(gen);
                Err(e)
            }
        }
    }

    /// 登记请求。同一 id 相同 payload 返回 Existing；不同 payload 返回 Conflict。
    pub fn begin_request(&self, id: &str, payload_hash: u64) -> BeginRequest {
        let Ok(mut table) = self.requests.lock() else {
            return BeginRequest::Full;
        };
        if let Some(entry) = table.entries.get(id) {
            return if entry.payload_hash == payload_hash {
                BeginRequest::Existing
            } else {
                BeginRequest::Conflict
            };
        }
        if table.entries.len() >= MAX_TRACKED_REQUESTS && !table.evict_one_completed() {
            return BeginRequest::Full;
        }
        table.entries.insert(
            id.to_string(),
            RequestEntry { payload_hash, response: None, run_id: None },
        );
        table.order.push_back(id.to_string());
        // 唤醒 attach：控制循环先读 run、后读 attach，但 run 在独立线程里登记；
        // attach 可能先到，短暂等登记而不是误报 not_found。
        self.cv.notify_all();
        BeginRequest::New
    }

    /// 等待请求 id 出现在表中（attach 与并发 run 登记的竞态窗口）。
    pub fn wait_registered(&self, id: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let Ok(mut table) = self.requests.lock() else { return false };
        loop {
            if table.entries.contains_key(id) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let Ok((next, _)) = self.cv.wait_timeout(table, deadline - now) else { return false };
            table = next;
        }
    }

    /// 运行结束：缓存完整响应并唤醒等待同一请求的重复调用。
    pub fn finish_request(&self, id: &str, run_id: &str, response: Envelope) {
        if let Ok(mut table) = self.requests.lock() {
            if let Some(entry) = table.entries.get_mut(id) {
                entry.response = Some(response);
                entry.run_id = Some(run_id.to_string());
            }
        }
        self.cv.notify_all();
    }

    /// 重复请求等待原运行结束。超时返回 None（由调用方转成 `request_timeout`）。
    pub fn wait_request(&self, id: &str) -> Option<Envelope> {
        let deadline = Instant::now() + WAIT_REQUEST_TIMEOUT;
        let mut table = self.requests.lock().ok()?;
        loop {
            if let Some(entry) = table.entries.get(id) {
                if let Some(resp) = &entry.response {
                    return Some(resp.clone());
                }
            } else {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self.cv.wait_timeout(table, deadline - now).ok()?;
            table = next;
        }
    }

    /// 请求 id 是否仍在请求表里（运行中或已完成未淘汰）。
    pub fn has_request(&self, id: &str) -> bool {
        self.requests
            .lock()
            .map(|t| t.entries.contains_key(id))
            .unwrap_or(false)
    }

    pub fn cached_request(&self, id: &str) -> Option<Envelope> {
        self.requests
            .lock()
            .ok()
            .and_then(|t| t.entries.get(id).and_then(|e| e.response.clone()))
    }

    pub fn request_run_id(&self, id: &str) -> Option<String> {
        self.requests
            .lock()
            .ok()
            .and_then(|t| t.entries.get(id).and_then(|e| e.run_id.clone()))
    }

    /// 是否有未完成/未取回的请求。基座断开宽限据此决定是否继续等重连。
    pub fn has_pending(&self) -> bool {
        self.requests
            .lock()
            .map(|t| !t.entries.is_empty())
            .unwrap_or(false)
    }
}

/// 会话状态：是否可恢复、当前连接数、断开时刻。
struct SessionState {
    active: usize,
    ever_connected: bool,
    resumable: bool,
    disconnected_at: Option<Instant>,
}

/// 基座级控制会话中心：Runtime 只装配一次，跨控制连接复用。
pub struct ControlHub {
    link: Arc<ControlLink>,
    runtime: Mutex<Option<Arc<Runtime>>>,
    session: Mutex<SessionState>,
    grace_ms: AtomicU64,
    monitor_started: AtomicBool,
}

impl Default for ControlHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlHub {
    pub fn new() -> Self {
        Self {
            link: Arc::new(ControlLink::new()),
            runtime: Mutex::new(None),
            session: Mutex::new(SessionState {
                active: 0,
                ever_connected: false,
                resumable: false,
                disconnected_at: None,
            }),
            grace_ms: AtomicU64::new(0),
            monitor_started: AtomicBool::new(false),
        }
    }

    pub fn link(&self) -> Arc<ControlLink> {
        self.link.clone()
    }

    pub fn set_grace(&self, grace: Duration) {
        self.grace_ms.store(grace.as_millis() as u64, Ordering::SeqCst);
    }

    pub fn grace(&self) -> Duration {
        Duration::from_millis(self.grace_ms.load(Ordering::SeqCst))
    }

    /// 首次控制连接时装配 Runtime；之后复用。`recover_interrupted_delegates` 只跑一次。
    pub fn runtime_or_build(
        &self,
        manifest: &Arc<Manifest>,
        server: &PipelineServer,
        frontend: Arc<dyn Frontend>,
    ) -> Result<Arc<Runtime>> {
        let mut slot = self
            .runtime
            .lock()
            .map_err(|_| AgentError::Pipeline("control runtime poisoned".to_string()))?;
        if let Some(rt) = slot.as_ref() {
            return Ok(rt.clone());
        }
        let rt = Arc::new(Runtime::build(manifest.as_ref(), Some(server), frontend)?);
        crate::engine::run_loop::recover_interrupted_delegates(&rt);
        *slot = Some(rt.clone());
        Ok(rt)
    }

    /// 一条控制连接完成握手：登记会话。返回是否可恢复。
    pub fn open(&self, session_id: Option<&str>) -> bool {
        let mut s = match self.session.lock() {
            Ok(s) => s,
            Err(_) => return false,
        };
        s.active += 1;
        s.ever_connected = true;
        s.disconnected_at = None;
        if session_id.map(|v| !v.is_empty()).unwrap_or(false) {
            s.resumable = true;
        }
        s.resumable
    }

    /// 控制连接结束。返回 `true` 表示旧语义下应立即关停基座（不可恢复会话）。
    pub fn close(&self) -> bool {
        let mut s = match self.session.lock() {
            Ok(s) => s,
            Err(_) => return true,
        };
        s.active = s.active.saturating_sub(1);
        if s.active == 0 {
            s.disconnected_at = Some(Instant::now());
        }
        !s.resumable
    }

    /// 宽限期监控：可恢复会话断开后，等 in-flight/未取回结果结束或宽限到期。
    pub fn should_shutdown(&self, in_flight: u64) -> bool {
        let s = match self.session.lock() {
            Ok(s) => s,
            Err(_) => return true,
        };
        if s.active > 0 || !s.ever_connected {
            return false;
        }
        if !s.resumable {
            return true;
        }
        // 在途运行钉住基座：宽限不是运行超时，长任务不能因为客户端暂时断线被杀。
        // 运行结束后结果进缓存，再按宽限给客户端重连取结果的机会。
        if in_flight > 0 {
            return false;
        }
        if !self.link.has_pending() {
            return true;
        }
        match s.disconnected_at {
            Some(t) => t.elapsed() >= self.grace(),
            None => false,
        }
    }

    /// 启动宽限监控（幂等）。只在第一条控制连接建立后调用。
    pub fn spawn_monitor(self: &Arc<Self>, server: PipelineServer) {
        if self.monitor_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let hub = self.clone();
        thread::Builder::new()
            .name("agentkit-control-grace".to_string())
            .spawn(move || loop {
                thread::sleep(Duration::from_millis(200));
                let in_flight = server.supervisor_state.in_flight.load(Ordering::SeqCst)
                    + crate::engine::run_loop::running_async_delegates();
                if hub.should_shutdown(in_flight) {
                    eprintln!("[control] session closed and no pending work; shutting down base");
                    server.request_shutdown();
                    return;
                }
            })
            .ok();
    }
}

/// 请求 payload 的稳定哈希（零堆分配流式哈希）：同一进程内用于识别"同一请求 id 的相同重放"。
pub fn payload_hash(payload: &Value) -> u64 {
    struct HashWriter(std::collections::hash_map::DefaultHasher);
    impl Write for HashWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut w = HashWriter(std::collections::hash_map::DefaultHasher::new());
    let _ = serde_json::to_writer(&mut w, payload);
    w.0.finish()
}

/// 读取宽限期环境变量：`AGENT_KIT_CONTROL_GRACE_MS`（缺省 30s；0 = 关闭恢复窗口）。
pub fn control_grace_from_env() -> Duration {
    match std::env::var("AGENT_KIT_CONTROL_GRACE_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(ms) => Duration::from_millis(ms),
        None => DEFAULT_CONTROL_GRACE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_request_same_payload_is_existing() {
        let link = ControlLink::new();
        assert_eq!(link.begin_request("r1", 42), BeginRequest::New);
        assert_eq!(link.begin_request("r1", 42), BeginRequest::Existing);
        assert_eq!(link.begin_request("r1", 43), BeginRequest::Conflict);
    }

    #[test]
    fn finished_request_is_visible_to_waiter_and_cache() {
        let link = Arc::new(ControlLink::new());
        assert_eq!(link.begin_request("r1", 1), BeginRequest::New);
        let waiter = link.clone();
        let t = thread::spawn(move || waiter.wait_request("r1"));
        thread::sleep(Duration::from_millis(20));
        link.finish_request("r1", "run-1", Envelope::response("r1", serde_json::json!({"ok": true})));
        let got = t.join().unwrap().expect("waiter must wake");
        assert_eq!(got.payload["ok"], true);
        assert!(link.cached_request("r1").is_some());
        assert_eq!(link.request_run_id("r1").as_deref(), Some("run-1"));
    }

    #[test]
    fn unbind_is_generation_scoped() {
        let link = ControlLink::new();
        let w1 = SharedWriter::split(Box::new(std::io::sink()));
        let g1 = link.bind(w1);
        let w2 = SharedWriter::split(Box::new(std::io::sink()));
        let g2 = link.bind(w2);
        assert_ne!(g1, g2);
        link.unbind(g1);
        assert!(link.has_writer(), "old generation must not clear the new writer");
        link.unbind(g2);
        assert!(!link.has_writer());
    }

    #[test]
    fn grace_shutdown_only_with_resumable_session_and_expired_window() {
        let hub = ControlHub::new();
        assert!(!hub.should_shutdown(0), "never connected: keep serving");
        hub.open(Some("s1"));
        assert!(!hub.should_shutdown(0), "active connection");
        assert!(!hub.close());
        hub.set_grace(Duration::from_millis(0));
        assert!(hub.should_shutdown(0), "zero grace = old behavior");
    }

    #[test]
    fn inflight_run_pins_base_past_grace() {
        let hub = ControlHub::new();
        hub.open(Some("s1"));
        assert!(!hub.close());
        hub.set_grace(Duration::from_millis(0));
        assert!(!hub.should_shutdown(1), "in-flight run must pin the base, not be killed by grace");
        assert!(hub.should_shutdown(0), "after the run finishes and no result is pending: shutdown");
    }

    #[test]
    fn non_resumable_session_closes_immediately() {
        let hub = ControlHub::new();
        hub.open(None);
        assert!(hub.close(), "session without session_id keeps old shutdown semantics");
        assert!(hub.should_shutdown(0));
    }
}
