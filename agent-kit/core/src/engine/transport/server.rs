use std::collections::{BTreeMap, HashMap};
use std::io::BufReader;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::codec::{read_frame, write_frame};
use super::envelope::{Envelope, Kind};
use crate::error::{AgentError, Result};
use crate::contracts::ToolSpec;
use crate::engine::registry::manifest::{Manifest, Mode};
use crate::engine::registry::slots;

#[derive(Debug, Clone, Serialize)]
pub struct AcceptedSlot {
    pub slot: String,
    pub mode: Mode,
}

/// 握手协商出的管线能力。未声明任何能力的旧插件按全 false 处理（串行、无取消、无流式）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    /// 支持同连接多个在途请求。
    #[serde(default)]
    pub multiplex: bool,
    /// 支持 cancel 帧（内核超时后请求插件放弃执行）。
    #[serde(default)]
    pub cancel: bool,
    /// 支持 llm.delta 流式增量事件。
    #[serde(default)]
    pub streaming: bool,
    /// 支持 llm 请求的增量历史传输：消息按基准 id + 后缀发送，插件侧缓存重建。
    #[serde(default)]
    pub incremental_history: bool,
    /// 支持 ping/pong 心跳：声明后内核按间隔发 ping，插件须回 pong。
    #[serde(default)]
    pub heartbeat: bool,
}

#[derive(Deserialize)]
struct Hello {
    protocol: u32,
    #[serde(default)]
    plugin: String,
    #[serde(default)]
    version: String,
    /// "plugin"（默认）：提供扩展实现；"control"：应用入口，用来下发任务。
    #[serde(default)]
    role: String,
    /// 启动口令。基座由入口进程拉起时用环境变量传入，防止本机其他进程接入。
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    implements: Vec<Implements>,
    /// 插件可同时处理的请求数，0 视为 1。仅在声明 multiplex 能力时生效。
    #[serde(default)]
    max_in_flight: usize,
    #[serde(default)]
    capabilities: Capabilities,
}

#[derive(Deserialize)]
struct Implements {
    slot: String,
    mode: Mode,
    #[serde(default)]
    tools: Vec<ToolSpec>,
}

/// 读线程分发给等待调用者的一帧。
enum Incoming {
    /// 流式增量（id 匹配的事件帧，如 llm.delta）。
    Delta(Value),
    /// 在途请求的最终响应。
    Done(Result<Value>),
}

/// 连接的共享部分：写端、"请求 id → 等待通道"表、并发许可与断开原因。
struct ConnInner {
    /// 未拆分（Boxed/非 Unix TLS）时的共享读写端；拆分模式为 None。
    writer: Option<Mutex<super::tls::Conn>>,
    /// 拆分模式的独立写端（普通 TCP 克隆 / TLS split driver）。
    split_writer: Option<Mutex<Box<dyn std::io::Write + Send>>>,
    waiters: Mutex<HashMap<String, Sender<Incoming>>>,
    seq: AtomicU64,
    /// 剩余并发许可，配合条件变量实现按 max_in_flight 限流。
    permits: Mutex<usize>,
    permits_cv: Condvar,
    /// Some(原因) 表示连接已断开，之后所有调用立刻失败。
    closed: Mutex<Option<String>>,
    /// 最近一次收到对端帧的时间（任何帧都算），心跳据此判定半开连接。
    last_rx: Mutex<Instant>,
    /// 协商出的并发上限（串行/未声明 multiplex 时为 1）。
    max_in_flight: usize,
    /// 串行模式（无法拆分读端）：整个调用持写锁——写请求后同一连接读到响应；
    /// multiplex 能力自动降级为单在途。
    serial: bool,
}

impl ConnInner {
    /// 发一帧：拆分模式走独立写端，串行模式走共享 Conn。
    fn write_env(&self, env: &Envelope) -> Result<()> {
        let res = if let Some(writer) = &self.split_writer {
            let mut w = writer
                .lock()
                .map_err(|_| AgentError::Pipeline("connection writer poisoned".to_string()))?;
            write_frame(&mut **w, env)
        } else if let Some(writer) = &self.writer {
            let mut w = writer
                .lock()
                .map_err(|_| AgentError::Pipeline("connection writer poisoned".to_string()))?;
            write_frame(&mut *w, env)
        } else {
            Err(AgentError::Pipeline("connection has no writer".to_string()))
        };
        if res.is_ok() {
            crate::engine::metrics::shared_metrics()
                .pipeline_messages_total
                .fetch_add(1, Ordering::Relaxed);
        }
        res
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ConnInner {
    fn acquire_permit(&self, deadline: Instant) -> Result<()> {
        let mut left = self.permits.lock().map_err(|_| AgentError::Pipeline("permits poisoned".to_string()))?;
        loop {
            if self.is_closed() {
                return Err(AgentError::Pipeline(self.close_reason()));
            }
            if *left > 0 {
                *left -= 1;
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(AgentError::Pipeline("plugin is saturated: no in-flight slot before deadline".to_string()));
            }
            let (l, _) = self
                .permits_cv
                .wait_timeout(left, deadline - now)
                .map_err(|_| AgentError::Pipeline("permits poisoned".to_string()))?;
            left = l;
        }
    }

    fn release_permit(&self) {
        if let Ok(mut left) = self.permits.lock() {
            *left += 1;
        }
        // 单次仅释放 1 个许可，用 notify_one 避免高并发下的惊群效应（close() 仍用 notify_all）。
        self.permits_cv.notify_one();
    }

    /// 最近一次收到对端帧的时间（任何帧都算），心跳据此判定半开连接。
    fn touch(&self) {
        if let Ok(mut t) = self.last_rx.lock() {
            *t = Instant::now();
        }
    }

    fn idle_for(&self) -> Duration {
        self.last_rx.lock().map(|t| t.elapsed()).unwrap_or_default()
    }

    fn is_closed(&self) -> bool {
        self.closed.lock().map(|c| c.is_some()).unwrap_or(true)
    }

    fn close_reason(&self) -> String {
        self.closed.lock().ok().and_then(|c| c.clone()).unwrap_or_else(|| "connection closed".to_string())
    }

    /// 连接断开：记录原因并唤醒所有等待者与等许可的线程。幂等。
    fn close(&self, reason: &str) {
        if let Ok(mut c) = self.closed.lock() {
            if c.is_some() {
                return;
            }
            *c = Some(reason.to_string());
        }
        if let Ok(mut waiters) = self.waiters.lock() {
            for (_, tx) in waiters.drain() {
                let _ = tx.send(Incoming::Done(Err(AgentError::Pipeline(format!(
                    "plugin connection closed: {reason}"
                )))));
            }
        }
        self.permits_cv.notify_all();
    }
}

/// 一次在途调用的清理哨兵：无论正常返回、超时还是 panic，都注销等待者并归还许可。
struct CallSlot {
    inner: Arc<ConnInner>,
    id: String,
}

impl Drop for CallSlot {
    fn drop(&mut self) {
        if let Ok(mut waiters) = self.inner.waiters.lock() {
            waiters.remove(&self.id);
        }
        self.inner.release_permit();
    }
}

/// 为一个已握手的流建立连接状态：拆分读写端、启动读线程与心跳。
///
/// 拆分失败（Boxed/非 Unix TLS）→ 串行模式，multiplex 自动降级为 1。
fn build_conn_inner(
    name: &str,
    stream: super::tls::Conn,
    hello: &Hello,
    heartbeat: Duration,
) -> Arc<ConnInner> {
    let (serial, reader, writer, split_writer) = match stream.split_io() {
        Ok((reader, writer)) => (false, Some(reader), None, Some(Mutex::new(writer))),
        Err(conn) => {
            crate::elog!(
                "[pipeline] plugin '{}' cannot split stream: serial mode（multiplex 降级为单在途）",
                name
            );
            (true, None, Some(Mutex::new(conn)), None)
        }
    };
    let max_in_flight = if serial || !hello.capabilities.multiplex {
        1
    } else {
        hello.max_in_flight.max(1)
    };
    let inner = Arc::new(ConnInner {
        writer,
        split_writer,
        waiters: Mutex::new(HashMap::new()),
        seq: AtomicU64::new(1),
        permits: Mutex::new(max_in_flight),
        permits_cv: Condvar::new(),
        closed: Mutex::new(None),
        last_rx: Mutex::new(Instant::now()),
        max_in_flight,
        serial,
    });
    if let Some(reader) = reader {
        let inner_for_reader = inner.clone();
        thread::spawn(move || read_loop(reader, &inner_for_reader));
    }
    // 心跳只在可拆分的连接上启用：串行模式没有独立读线程，pong 只能在下一次
    // 调用读响应时顺带看到，无法区分“空闲”和“半开”，误杀风险大于收益。
    if hello.capabilities.heartbeat && !heartbeat.is_zero() && !serial {
        spawn_heartbeat(&inner, heartbeat);
    }
    inner
}

/// 一个已握手成功的插件连接。
///
/// 两种驱动方式（握手时按流类型自动选择）：
/// - **多路复用**（普通 TCP，可克隆读线程）：`call_*` 只在写帧时短暂持写锁，
///   随后在自己的通道上等待；专门的读线程按请求 id 分发响应与流式增量，
///   连接断开时唤醒所有等待者。
/// - **串行**（TLS/Boxed 流，读线程不可克隆）：同一连接同时一个在途请求，
///   写请求后原地读到响应；multiplex 能力自动降级为 1，超时会关闭连接。
///
/// 并发上限来自握手的 `max_in_flight`（未声明为 1，即旧插件的串行语义）。
pub struct PluginConn {
    pub name: String,
    pub version: String,
    /// 握手时被接受的槽位。
    pub slots: Vec<AcceptedSlot>,
    /// 插件在 `tools` 槽位上声明的工具。
    pub tools: Vec<ToolSpec>,
    /// 握手声明的并发上限。
    pub max_in_flight: usize,
    /// 握手协商出的能力。
    pub capabilities: Capabilities,
    /// 当前连接。插件断线重连时原地替换——槽位持有的是这个稳定句柄，
    /// 新连接握手完成后后续调用自动走新连接。
    inner: Mutex<Arc<ConnInner>>,
}

impl PluginConn {
    fn new(
        name: String,
        version: String,
        slots: Vec<AcceptedSlot>,
        tools: Vec<ToolSpec>,
        stream: super::tls::Conn,
        hello: &Hello,
        heartbeat: Duration,
    ) -> Result<Arc<PluginConn>> {
        let inner = build_conn_inner(&name, stream, hello, heartbeat);
        let max_in_flight = inner.max_in_flight;
        Ok(Arc::new(PluginConn {
            name,
            version,
            slots,
            tools,
            max_in_flight,
            capabilities: hello.capabilities,
            inner: Mutex::new(inner),
        }))
    }

    /// 当前连接快照。调用开始时取一次，本次调用期间重连不会把请求拆到两条连接上。
    fn current(&self) -> Result<Arc<ConnInner>> {
        self.inner
            .lock()
            .map(|g| Arc::clone(&g))
            .map_err(|_| AgentError::Pipeline("connection state poisoned".to_string()))
    }

    /// 用新握手连接替换旧连接（插件重连）。旧在途调用随即收到断开错误。
    fn rebind(&self, new_inner: Arc<ConnInner>) {
        if let Ok(mut slot) = self.inner.lock() {
            let old = std::mem::replace(&mut *slot, new_inner);
            old.close("plugin reconnected");
        }
    }

    /// 连接是否已断开（测试/运维观测用）。
    pub fn is_closed(&self) -> bool {
        self.current().map(|i| i.is_closed()).unwrap_or(true)
    }

    /// 默认 30 秒超时。
    pub fn call(&self, slot: &str, method: &str, trace_id: &str, payload: Value) -> Result<Value> {
        self.call_timeout(slot, method, trace_id, payload, Duration::from_secs(30))
    }

    /// 等待响应最多 `timeout`。超时返回错误并（插件支持时）发 cancel；晚到的响应按 id 丢弃。
    pub fn call_timeout(&self, slot: &str, method: &str, trace_id: &str, payload: Value, timeout: Duration) -> Result<Value> {
        self.call_streaming(slot, method, trace_id, payload, timeout, &mut |_| Ok(()))
    }

    /// 同 [`call_timeout`](Self::call_timeout)，但把 id 匹配的事件帧作为流式增量交给 `on_delta`。
    pub fn call_streaming(
        &self,
        slot: &str,
        method: &str,
        trace_id: &str,
        payload: Value,
        timeout: Duration,
        on_delta: &mut dyn FnMut(&Value) -> Result<()>,
    ) -> Result<Value> {
        let inner = self.current()?;
        let deadline = Instant::now() + timeout;
        inner.acquire_permit(deadline)?;
        let id = format!("c{}", inner.seq.fetch_add(1, Ordering::SeqCst));
        // 清理哨兵：下面的任何返回路径（含 ? 提前返回）都会注销等待者并归还许可。
        let _slot = CallSlot { inner: inner.clone(), id: id.clone() };

        if inner.serial {
            return self.call_serial(&inner, &id, slot, method, trace_id, payload, deadline, timeout, on_delta);
        }

        let (tx, rx) = std::sync::mpsc::channel();
        if let Ok(mut waiters) = inner.waiters.lock() {
            waiters.insert(id.clone(), tx);
        }

        {
            let env = Envelope::request(&id, slot, method, trace_id, payload)
                .with_deadline(epoch_ms().saturating_add(timeout.as_millis() as u64));
            if let Err(e) = inner.write_env(&env) {
                inner.close(&e.to_string());
                return Err(e);
            }
        }

        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.try_cancel(&inner, &id);
                return Err(AgentError::Pipeline(format!("plugin '{}' timed out after {} ms", self.name, timeout.as_millis())));
            }
            match rx.recv_timeout(left) {
                Ok(Incoming::Delta(delta)) => {
                    if let Err(e) = on_delta(&delta) {
                        self.try_cancel(&inner, &id);
                        return Err(e);
                    }
                }
                Ok(Incoming::Done(result)) => return result,
                Err(RecvTimeoutError::Timeout) => {
                    self.try_cancel(&inner, &id);
                    return Err(AgentError::Pipeline(format!(
                        "plugin '{}' timed out after {} ms",
                        self.name,
                        timeout.as_millis()
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(AgentError::Pipeline(format!(
                        "plugin '{}': {}",
                        self.name,
                        inner.close_reason()
                    )));
                }
            }
        }
    }

    /// 串行模式调用（TLS/Boxed 连接）：整个调用持写锁——写请求后在同一连接上
    /// 读帧直到本请求的响应。读超时作用于底层 socket（每次调用设置剩余时限）；
    /// **超时或传输错误会关闭连接**（帧边界可能已被部分消费，无法安全续用）。
    /// 非本请求 id 的响应/事件是此前超时调用的残留——排干丢弃。
    #[allow(clippy::too_many_arguments)]
    fn call_serial(
        &self,
        inner: &Arc<ConnInner>,
        id: &str,
        slot: &str,
        method: &str,
        trace_id: &str,
        payload: Value,
        deadline: Instant,
        timeout: Duration,
        on_delta: &mut dyn FnMut(&Value) -> Result<()>,
    ) -> Result<Value> {
        let mut guard = inner
            .writer
            .as_ref()
            .ok_or_else(|| AgentError::Pipeline(format!("connection to '{}' has no serial writer", self.name)))?
            .lock()
            .map_err(|_| AgentError::Pipeline(format!("connection to '{}' is poisoned", self.name)))?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(AgentError::Pipeline(format!("plugin '{}' timed out after {} ms", self.name, timeout.as_millis())));
        }
        guard.set_socket_options(Some(left));
        let env = Envelope::request(id, slot, method, trace_id, payload)
            .with_deadline(epoch_ms().saturating_add(timeout.as_millis() as u64));
        if let Err(e) = write_frame(&mut *guard, &env) {
            inner.close(&e.to_string());
            return Err(e);
        }
        let outcome: Result<Value> = loop {
            if Instant::now() >= deadline {
                break Err(AgentError::Pipeline(format!("plugin '{}' timed out after {} ms", self.name, timeout.as_millis())));
            }
            match read_frame(&mut *guard) {
                Ok(None) => break Err(AgentError::Pipeline(format!("plugin '{}' disconnected (eof)", self.name))),
                Ok(Some(frame)) => match frame.kind {
                    Kind::Response if frame.id == id => break match frame.error {
                        Some(e) => Err(AgentError::Remote(e.code, e.message)),
                        None => Ok(frame.payload),
                    },
                    Kind::Event if frame.id == id => {
                        // 流式增量（llm.delta）：回调失败时连接帧边界完好，
                        // 保留连接（残留响应用下一次调用排干）。
                        if let Err(e) = on_delta(&frame.payload) {
                            break Err(e);
                        }
                    }
                    // 串行下没有并发在途：其他 id 的帧是历史残留——排干。
                    _ => {}
                },
                Err(e) => break Err(e),
            }
        };
        guard.set_socket_options(None);
        match outcome {
            Ok(v) => Ok(v),
            Err(e) => {
                let terminal = inner.is_closed()
                    || matches!(e, AgentError::Io(ref io) if matches!(io.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut))
                    || e.to_string().contains("timed out")
                    || e.to_string().contains("disconnected");
                if terminal {
                    // 帧边界不可信/对端可能仍在发旧响应——先 cancel 再关闭连接。
                    if self.capabilities.cancel {
                        let _ = write_frame(&mut *guard, &Envelope::cancel(id));
                    }
                    inner.close(&e.to_string());
                }
                Err(e)
            }
        }
    }

    /// 请求插件放弃某个在途请求；插件不支持取消或连接已断开时静默跳过。
    fn try_cancel(&self, inner: &Arc<ConnInner>, id: &str) {
        if !self.capabilities.cancel {
            return;
        }
        let _ = inner.write_env(&Envelope::cancel(id));
    }
}

/// 每个插件连接一个读线程：按请求 id 分发响应与增量，直到连接断开。
fn read_loop<R: std::io::Read>(reader: R, inner: &ConnInner) {
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    loop {
        match read_frame(&mut reader) {
            Ok(Some(env)) => {
                inner.touch();
                crate::engine::metrics::shared_metrics()
                    .pipeline_messages_total
                    .fetch_add(1, Ordering::Relaxed);
                match env.kind {
                    Kind::Response => {
                        let tx = inner.waiters.lock().ok().and_then(|mut w| w.remove(&env.id));
                        let Some(tx) = tx else { continue };
                        let done = match env.error {
                            Some(e) => Err(AgentError::Remote(e.code, e.message)),
                            None => Ok(env.payload),
                        };
                        let _ = tx.send(Incoming::Done(done));
                    }
                    Kind::Event => {
                        // 流式增量按请求 id 路由；没有等待者（已超时/取消）就丢弃。
                        let tx = inner.waiters.lock().ok().and_then(|w| w.get(&env.id).cloned());
                        if let Some(tx) = tx {
                            let _ = tx.send(Incoming::Delta(env.payload));
                        }
                    }
                    // 对端心跳探测 → 原样回 pong（插件也可主动探测内核）。
                    Kind::Ping => {
                        let _ = inner.write_env(&Envelope::pong(&env.id));
                    }
                    // pong 更新 last_rx 即可，无需路由。
                    _ => {}
                }
            }
            Ok(None) => {
                inner.close("plugin disconnected");
                return;
            }
            Err(e) => {
                inner.close(&e.to_string());
                return;
            }
        }
    }
}

/// 心跳线程：每个间隔发一次 ping；连续两个间隔没有收到任何帧就判定半开并断开。
fn spawn_heartbeat(inner: &Arc<ConnInner>, interval: Duration) {
    let weak = Arc::downgrade(inner);
    let _ = thread::Builder::new().name("plugin-heartbeat".into()).spawn(move || {
        let mut seq = 0u64;
        loop {
            thread::sleep(interval);
            let Some(inner) = weak.upgrade() else { return };
            if inner.is_closed() {
                return;
            }
            if inner.idle_for() > interval.saturating_mul(2) {
                inner.close(&format!(
                    "heartbeat timeout: no frame for {} ms (interval {} ms)",
                    inner.idle_for().as_millis(),
                    interval.as_millis()
                ));
                return;
            }
            seq += 1;
            if inner.write_env(&Envelope::ping(&format!("hb{seq}"))).is_err() {
                return;
            }
        }
    });
}

/// 心跳间隔：`AGENT_KIT_HEARTBEAT_MS`（缺省 30000；0 关闭；下限 10ms）。
pub fn heartbeat_interval() -> Duration {
    match std::env::var("AGENT_KIT_HEARTBEAT_MS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => Duration::ZERO,
        Some(ms) => Duration::from_millis(ms.max(10)),
        None => Duration::from_secs(30),
    }
}

type Registry = Arc<Mutex<BTreeMap<String, Arc<PluginConn>>>>;

/// 握手阶段（等 hello 帧）的 socket 读超时：挡住"连上不发话"的死连接。
/// **握手完成后必须清除**——插件响应（llm_timeout_ms 缺省 120s）与控制请求的等待
/// 都由协议层 deadline 承载；SO_RCVTIMEO 若一直保留，任何超过它的慢响应/空闲连接
/// 都会被内核误判为断开（慢 LLM 调用失败、空闲插件被关、空闲控制连接会关停基座）。
pub const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// 默认并发连接上限（防无界 thread::spawn 耗尽 OS 线程；可通过 AGENT_KIT_MAX_CONNECTIONS 覆盖）。
const DEFAULT_MAX_CONNECTIONS: usize = 1024;

fn max_connections_from_env() -> usize {
    std::env::var("AGENT_KIT_MAX_CONNECTIONS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_CONNECTIONS)
}

struct ConnCountGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ConnCountGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
        crate::engine::metrics::shared_metrics()
            .connections_active
            .fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct PipelineServer {
    plugins: Registry,
    plugins_cv: Arc<Condvar>,
    addr: SocketAddr,
    shutdown: Arc<(Mutex<bool>, Condvar)>,
    /// 插件连接心跳间隔（零 = 关闭）。只有声明 heartbeat 能力的插件参与。
    heartbeat: Duration,
    pub supervisor_state: Arc<crate::engine::supervisor::ShutdownState>,
    /// 控制会话中心：Runtime 跨控制连接复用，承载请求幂等/结果缓存/宽限期。
    control: Arc<crate::engine::control::ControlHub>,
}

impl PipelineServer {
    /// 在 `addr` 上监听（可用 `127.0.0.1:0` 让系统分配端口），后台线程接收连接。
    pub fn start(manifest: Arc<Manifest>, addr: &str) -> Result<PipelineServer> {
        Self::start_with(manifest, addr, None)
    }

    /// 同 [`start`](Self::start)，但要求所有连接在 hello 中带上 `token`。
    pub fn start_with(manifest: Arc<Manifest>, addr: &str, token: Option<String>) -> Result<PipelineServer> {
        Self::start_with_tls(manifest, addr, token.map(|t| vec![t]), None)
    }

    /// TLS/认证变体：
    /// - `tokens`: 认证令牌集合（Some = 必须命中其一；None = 不启用）；
    /// - `tls`: Some = 监听升级为 TLS（证书/私钥经 TlsConfig）。
    pub fn start_with_tls(
        manifest: Arc<Manifest>,
        addr: &str,
        tokens: Option<Vec<String>>,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Result<PipelineServer> {
        Self::start_with_tls_handshake_timeout(manifest, addr, tokens, tls, HANDSHAKE_READ_TIMEOUT)
    }

    /// 握手读超时可注入的变体（测试用小超时验证"握手后清除"语义，生产走默认）。
    pub fn start_with_tls_handshake_timeout(
        manifest: Arc<Manifest>,
        addr: &str,
        tokens: Option<Vec<String>>,
        tls: Option<Arc<rustls::ServerConfig>>,
        handshake_timeout: Duration,
    ) -> Result<PipelineServer> {
        Self::start_with_knobs(manifest, addr, tokens, tls, handshake_timeout, heartbeat_interval())
    }

    /// 心跳间隔可注入的变体（测试用；生产走 `AGENT_KIT_HEARTBEAT_MS`）。
    pub fn start_with_heartbeat(
        manifest: Arc<Manifest>,
        addr: &str,
        tokens: Option<Vec<String>>,
        tls: Option<Arc<rustls::ServerConfig>>,
        heartbeat: Duration,
    ) -> Result<PipelineServer> {
        Self::start_with_knobs(manifest, addr, tokens, tls, HANDSHAKE_READ_TIMEOUT, heartbeat)
    }

    fn start_with_knobs(
        manifest: Arc<Manifest>,
        addr: &str,
        tokens: Option<Vec<String>>,
        tls: Option<Arc<rustls::ServerConfig>>,
        handshake_timeout: Duration,
        heartbeat: Duration,
    ) -> Result<PipelineServer> {
        let tls_config = tls.clone();
        let listener = TcpListener::bind(addr)
            .map_err(|e| AgentError::Pipeline(format!("cannot listen on {addr}: {e}")))?;
        let local = listener.local_addr()?;
        let server = PipelineServer {
            plugins: Arc::new(Mutex::new(BTreeMap::new())),
            plugins_cv: Arc::new(Condvar::new()),
            addr: local,
            shutdown: Arc::new((Mutex::new(false), Condvar::new())),
            heartbeat,
            supervisor_state: Arc::new(crate::engine::supervisor::ShutdownState::new()),
            control: Arc::new(crate::engine::control::ControlHub::new()),
        };
        let handle = server.clone();
        let max_conns = max_connections_from_env();
        let active_conns = Arc::new(AtomicUsize::new(0));
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else { continue };
                if active_conns.fetch_add(1, Ordering::Relaxed) >= max_conns {
                    active_conns.fetch_sub(1, Ordering::Relaxed);
                    eprintln!("[pipeline] max connections ({max_conns}) reached; rejecting incoming socket");
                    drop(stream);
                    continue;
                }
                crate::engine::metrics::shared_metrics()
                    .connections_active
                    .fetch_add(1, Ordering::Relaxed);
                let conn_guard = ConnCountGuard { active: active_conns.clone() };
                // socket 层选项（TCP_NODELAY / 握手读超时）在 TLS 包裹前设置——两种流
                // 都作用于底层 socket。超时只保护握手（等 hello 帧）；握手完成后由
                // handle_connection 清除，慢响应/空闲由协议层 deadline 承载。
                let _ = stream.set_read_timeout(Some(handshake_timeout));
                let _ = stream.set_nodelay(true);
                let manifest = manifest.clone();
                let handle = handle.clone();
                let tokens = tokens.clone();
                let tls = tls_config.clone();
                if let Err(e) = thread::Builder::new()
                    .name("agentkit-conn".to_string())
                    .spawn(move || {
                        let _conn_guard = conn_guard;
                        let conn = match &tls {
                            Some(cfg) => match super::tls::wrap_server(cfg, stream) {
                                Ok(tls_stream) => super::tls::Conn::Tls(Box::new(tls_stream)),
                                Err(e) => {
                                    eprintln!("[pipeline] TLS handshake failed: {e}");
                                    return;
                                }
                            },
                            None => super::tls::Conn::Plain(stream),
                        };
                        if let Err(e) = handle_connection(conn, &manifest, &handle, &tokens) {
                            eprintln!("[pipeline] connection ended: {e}");
                        }
                    })
                {
                    eprintln!("[pipeline] failed to spawn connection thread: {e}");
                }
            }
        });
        Ok(server)
    }

    /// 请求基座退出（入口断开或主动 shutdown 时调用）。
    pub fn request_shutdown(&self) {
        let (flag, cv) = &*self.shutdown;
        if let Ok(mut g) = flag.lock() {
            *g = true;
        }
        cv.notify_all();
    }

    /// 阻塞直到有人请求退出。
    pub fn wait_shutdown(&self) {
        let (flag, cv) = &*self.shutdown;
        let Ok(mut g) = flag.lock() else { return };
        while !*g {
            match cv.wait(g) {
                Ok(next) => g = next,
                Err(_) => return,
            }
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// 控制会话中心（Runtime 装配、请求幂等、断线宽限）。
    pub fn control_hub(&self) -> Arc<crate::engine::control::ControlHub> {
        self.control.clone()
    }

    pub fn plugin(&self, name: &str) -> Option<Arc<PluginConn>> {
        self.plugins.lock().ok()?.get(name).cloned()
    }

    /// 等待指定插件全部连上，返回超时仍缺失的插件名（基于 Condvar 唤醒，零轮询延迟）。
    pub fn wait_for(&self, names: &[String], timeout: Duration) -> Vec<String> {
        if names.is_empty() {
            return Vec::new();
        }
        let deadline = Instant::now() + timeout;
        let Ok(mut reg) = self.plugins.lock() else {
            return names.to_vec();
        };
        loop {
            let missing: Vec<String> = names.iter().filter(|n| !reg.contains_key(n.as_str())).cloned().collect();
            if missing.is_empty() {
                return missing;
            }
            let now = Instant::now();
            if now >= deadline {
                return missing;
            }
            let Ok((next, _)) = self.plugins_cv.wait_timeout(reg, deadline - now) else {
                return missing;
            };
            reg = next;
        }
    }
}

fn check_registered(manifest: &Manifest, plugin: &str, i: &Implements) -> std::result::Result<(), String> {
    let def = slots::find(&i.slot).ok_or_else(|| format!("unknown slot '{}'", i.slot))?;
    if !def.wired {
        return Err(format!(
            "slot '{}' does not support extensions yet (pipeline not wired); available builtins: {}",
            i.slot,
            def.builtins.join("/")
        ));
    }
    let resolved = manifest.resolve(&i.slot);
    if !resolved.enabled {
        return Err(format!("slot '{}' is disabled in manifest", i.slot));
    }
    // 降级链节点:插件声明 llm 实现且名字出现在任何槽位扩展的 fallback_to 中 → 放行
    // (它不占槽位,只为链式降级提供管线连接)。
    let in_fallback_chain = resolved.extensions.iter().any(|e| e.fallback_to.iter().any(|f| f == plugin));
    let registered = resolved.extensions.iter().any(|e| e.plugin == plugin && e.mode == i.mode) || in_fallback_chain;
    if !registered {
        return Err(format!("plugin '{plugin}' with mode {:?} is not registered for '{}' in manifest", i.mode, i.slot));
    }
    Ok(())
}

fn handle_connection(
    mut stream: super::tls::Conn,
    manifest: &Arc<Manifest>,
    server: &PipelineServer,
    token: &Option<Vec<String>>,
) -> Result<()> {
    let registry = &server.plugins;
    let first = read_frame(&mut stream)?
        .ok_or_else(|| AgentError::Pipeline("connection closed before hello".to_string()))?;
    if first.kind != Kind::Hello {
        return Err(AgentError::Pipeline("first frame must be hello".to_string()));
    }
    let hello: Hello = serde_json::from_value(first.payload.clone())?;

    let refuse = |stream: &mut super::tls::Conn, reason: &str| -> Result<()> {
        let payload = json!({ "accepted": [], "rejected": [{ "slot": "*", "reason": reason }], "error": reason });
        write_frame(stream, &Envelope::hello_ack(&first.id, payload))?;
        Err(AgentError::Pipeline(reason.to_string()))
    };
    if !super::tls::token_ok(token, hello.token.as_deref()) {
        return refuse(&mut stream, "bad token");
    }
    // 握手已完成（hello 帧读到、令牌已校验）——清除 accept 层的握手读超时。
    // 之后是长连接语义：插件响应/控制请求的等待由协议层 deadline 承载，socket 层
    // 超时若保留会把慢 LLM 响应、空闲插件、空闲控制连接误判为断开（控制连接断开
    // 还会连带关停整个基座）。
    stream.set_socket_options(None);
    match hello.role.as_str() {
        "" | "plugin" => {}
        "control" => {
            // 控制面也做协议版本门禁：不匹配时直接拒绝，避免运行到一半才发现字段语义不同。
            if hello.protocol != manifest.protocol_version {
                return refuse(
                    &mut stream,
                    &format!("protocol mismatch: client={} core={}", hello.protocol, manifest.protocol_version),
                );
            }
            return crate::engine::supervisor::serve_control(stream, &first, manifest, server, &server.supervisor_state);
        }
        other => return refuse(&mut stream, &format!("unknown role '{other}'")),
    }

    let mut accepted: Vec<AcceptedSlot> = vec![];
    let mut rejected: Vec<Value> = vec![];
    let mut tools: Vec<ToolSpec> = vec![];
    for i in &hello.implements {
        let verdict = if hello.protocol != manifest.protocol_version {
            Err(format!("protocol mismatch: plugin={} core={}", hello.protocol, manifest.protocol_version))
        } else {
            check_registered(manifest, &hello.plugin, i)
        };
        match verdict {
            Ok(()) => {
                if i.slot == "tools" {
                    tools.extend(i.tools.iter().cloned());
                }
                accepted.push(AcceptedSlot { slot: i.slot.clone(), mode: i.mode });
            }
            Err(reason) => rejected.push(json!({ "slot": i.slot, "reason": reason })),
        }
    }

    let ack = Envelope::hello_ack(
        &first.id,
        json!({
            "accepted": accepted,
            "rejected": rejected,
            // 回显协商结果：内核支持全部能力，声明即生效。
            "capabilities": hello.capabilities,
            "max_in_flight": if hello.capabilities.multiplex { hello.max_in_flight.max(1) } else { 1 },
        }),
    );
    write_frame(&mut stream, &ack)?;
    if accepted.is_empty() {
        return Err(AgentError::Pipeline(format!("plugin '{}' has no accepted slots", hello.plugin)));
    }

    // 同名插件重连：替换既有稳定句柄背后的连接，槽位里持有的 Arc 继续有效。
    // 槽位/能力声明以首次握手为准（同一插件二进制重连；变更需重启基座）。
    let existing = registry.lock().ok().and_then(|r| r.get(&hello.plugin).cloned());
    if let Some(existing) = existing {
        let inner = build_conn_inner(&hello.plugin, stream, &hello, server.heartbeat);
        existing.rebind(inner);
        eprintln!(
            "[pipeline] plugin '{}' reconnected (slots: {})",
            existing.name,
            existing.slots.iter().map(|s| s.slot.as_str()).collect::<Vec<_>>().join(", ")
        );
        return Ok(());
    }

    let conn = PluginConn::new(hello.plugin.clone(), hello.version.clone(), accepted, tools, stream, &hello, server.heartbeat)?;
    eprintln!(
        "[pipeline] plugin '{}' v{} connected, slots: {}, max_in_flight: {}",
        conn.name,
        conn.version,
        conn.slots.iter().map(|s| s.slot.as_str()).collect::<Vec<_>>().join(", "),
        conn.max_in_flight
    );
    registry
        .lock()
        .map_err(|_| AgentError::Pipeline("registry poisoned".to_string()))?
        .insert(conn.name.clone(), conn);
    server.plugins_cv.notify_all();
    Ok(())
}
