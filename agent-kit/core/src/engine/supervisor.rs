//! supervisor：基座的生命周期与控制连接。
//!
//! 入口进程（如 Java）拉起基座，基座监听、打印就绪行，随后入口用 `role = "control"` 连入，
//! 在这条连接上串行下发请求：
//!
//! | slot | method | payload | 响应 |
//! | --- | --- | --- | --- |
//! | `agent` | `run` | `{ input, profile?, session_id? }` | 运行结果（见 [`run_response`]） |
//! | `agent` | `resume` | `{ resume_token, approve }` | 运行结果 |
//! | `agent` | `scratch_put` | `{ session_id, namespace, value }` | `{}` |
//! | `agent` | `scratch_get` | `{ session_id, namespace }` | `{ value }`，不存在为 null |
//! | `agent` | `cancel` | `{ run_id }` | `{ cancelled: bool, run_id }`（协作式：步骤边界生效） |
//! | `agent` | `attach` | `{ request_id?, run_id?, last_event_seq? }` | 结果/事件补发（断线重连） |
//! | `agent` | `shutdown` | 无 | `{}`，随后基座退出 |
//!
//! 控制连接断开：旧客户端（hello 无 `session_id`）仍立即退出；带 `session_id` 的
//! 可恢复客户端进入宽限期，重连后用同一请求 id 重放即可取回结果（见 `control`）。

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::contracts::{Approval, ApprovalRequest, EventSource, Frontend, RunState, RunStatus};
use crate::engine::control::{
    control_grace_from_env, payload_hash, BeginRequest, ControlHub, ControlLink, SharedWriter,
};
use crate::engine::registry::manifest::Manifest;
use crate::engine::registry::Runtime;
use crate::engine::run_loop::{self, RunRequest};
use crate::engine::transport::codec::read_frame;
use crate::engine::transport::{Envelope, Kind, PipelineServer};
use crate::error::{AgentError, Result};

const SERVER_FEATURES: &[&str] =
    &["event_seq", "control_resume", "request_idempotency", "run_attach"];

/// 控制连接上的前端：无法当场审批，遇到"询问"就让运行挂起，等入口用恢复令牌回复。
/// 事件实时推送：订阅事件总线（带总线序号），把每个事件作为 `event` 帧写到当前
/// 控制连接。连接断开时只解除 writer 绑定，不杀运行；重连后继续推。
pub struct ControlFrontend {
    link: Arc<ControlLink>,
}

impl ControlFrontend {
    /// 测试/嵌入用：以共享 `Conn` 作为写端（内部建一个只绑定该连接的 link）。
    pub fn new(writer: Arc<Mutex<crate::engine::transport::tls::Conn>>) -> Self {
        let link = Arc::new(ControlLink::new());
        link.bind(SharedWriter::Conn(writer));
        ControlFrontend { link }
    }

    fn from_link(link: Arc<ControlLink>) -> Self {
        ControlFrontend { link }
    }
}

impl Frontend for ControlFrontend {
    fn name(&self) -> &str {
        "control"
    }

    fn attach(&self, source: &dyn EventSource) {
        let link = self.link.clone();
        source.subscribe_seq(Box::new(move |e, seq| {
            let payload = serde_json::to_value(e).unwrap_or(Value::Null);
            // 事件帧的 id 为空、payload 即事件本身；seq 供客户端断线去重/补发。
            // 没有连接时静默丢弃：最终 run 响应仍带完整 events。
            let _ = link.send(&Envelope::event_seq("", "", payload, seq));
        }));
    }

    fn approve(&self, req: &ApprovalRequest) -> Approval {
        eprintln!("[approval] pending: run {} tool {}: {}", req.run_id, req.tool, req.reason);
        Approval::Pending
    }
}

/// 基座的优雅关停状态：draining 后拒绝新任务，等待在途运行完成。
pub struct ShutdownState {
    pub draining: AtomicBool,
    pub in_flight: AtomicU64,
    pub started_at: Instant,
}

impl Default for ShutdownState {
    fn default() -> Self {
        Self::new()
    }
}

impl ShutdownState {
    pub fn new() -> Self {
        Self { draining: AtomicBool::new(false), in_flight: AtomicU64::new(0), started_at: Instant::now() }
    }
}

/// 基座模式：由入口进程拉起，生命周期跟随入口。
/// 支持 SIGTERM/SIGINT 优雅关停：停止接受新任务，等待在途运行完成（超时强制退出）。
pub fn serve_base(manifest_path: &str, listen: Option<&str>, exit_on_stdin_eof: bool) -> Result<()> {
    let manifest = Arc::new(Manifest::load(manifest_path)?);
    manifest.validate()?;
    let listen = listen.unwrap_or(&manifest.pipeline.listen).to_string();
    // 认证：AGENT_KIT_TOKENS（逗号分隔集合）优先，兼容 AGENT_KIT_TOKEN（单令牌）；
    // TLS：AGENT_KIT_TLS_CERT/KEY 设置后监听升级为 TLS（连接方需用原生 TLS 客户端）。
    // fail-closed：配置存在但无效（路径不可读/PEM 解析失败）直接启动失败——
    // 静默回落明文会让"以为加密了"的部署裸奔。
    let tokens = crate::engine::transport::tls::accepted_tokens();
    let tls = crate::engine::transport::tls::acceptor_from_env()
        .map_err(AgentError::Pipeline)?;

    // Prometheus 端点：环境变量优先，其次 manifest `pipeline.metrics_port`。
    // （在 manifest 被 start_with 移动前读取；端点渲染全局共享 Metrics 的真实数据。）
    let metrics_port = std::env::var("AGENT_KIT_METRICS_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .or(manifest.pipeline.metrics_port);
    let server = PipelineServer::start_with_tls(manifest, &listen, tokens, tls)?;
    // 控制连接断开的宽限期（仅对带 session_id 的可恢复客户端生效）。
    // 显式 0 恢复旧语义：控制连接一断基座立即退出。
    server.control_hub().set_grace(control_grace_from_env());
    // 入口靠这一行拿到实际端口；日志都走 stderr，stdout 只留给协议。
    if let Some(port) = metrics_port {
        // 绑定地址：缺省 127.0.0.1（指标无认证）；容器内被 Prometheus 抓取时
        // 经 AGENT_KIT_METRICS_BIND=0.0.0.0 开放到内部网络（不要发布到宿主机）。
        let metrics_bind = std::env::var("AGENT_KIT_METRICS_BIND")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        match crate::engine::metrics::start_metrics_server(
            crate::engine::metrics::shared_metrics(), &metrics_bind, port)
        {
            Ok(()) => {}
            Err(e) => {
                // 绑定失败不再静默：默认 WARNING（指标缺失），AGENT_KIT_METRICS_REQUIRED=1
                // 时 fail-closed（依赖指标告警的部署不应带病启动）。
                if std::env::var("AGENT_KIT_METRICS_REQUIRED").map(|v| v == "1").unwrap_or(false) {
                    return Err(AgentError::Pipeline(format!(
                        "metrics bind failed on 127.0.0.1:{port}: {e} (AGENT_KIT_METRICS_REQUIRED=1)"
                    )));
                }
                crate::elog!("[metrics] WARNING: bind failed on 127.0.0.1:{port}: {e} — /metrics 不可用（设 AGENT_KIT_METRICS_REQUIRED=1 可改为启动失败）");
            }
        }
    }

    // SIGTERM / SIGINT 优雅关停：draining → 等在途运行 → 超时强退。
    // 用 signal-hook iterator 的独立监视线程处理，回调只负责写入管道；
    // 不在信号处理上下文中调用 eprintln!/Mutex 等非 async-signal-safe 操作。
    let shutdown = Arc::new(ShutdownState::new());
    let sig_server = server.clone();
    let sig_shutdown = shutdown.clone();
    #[cfg(not(windows))]
    {
        let mut signals = signal_hook::iterator::Signals::new([
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGINT,
        ])?;
        std::thread::spawn(move || {
            for sig in signals.forever() {
                let name = if sig == signal_hook::consts::SIGTERM { "SIGTERM" } else { "SIGINT" };
                eprintln!("[serve] {name}: draining, waiting for in-flight runs");
                sig_shutdown.draining.store(true, Ordering::SeqCst);
                sig_server.request_shutdown();
            }
        });
    }
    #[cfg(windows)]
    {
        // signal-hook 的 iterator 模块在 Windows 上不存在；用 flag::register（信号处理器里
        // 只做原子存储）+ 独立轮询线程达到同样的安全语义。
        let got = Arc::new(AtomicBool::new(false));
        for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            signal_hook::flag::register(signal, got.clone())?;
        }
        std::thread::spawn(move || {
            while !got.swap(false, Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
            }
            eprintln!("[serve] termination signal: draining, waiting for in-flight runs");
            sig_shutdown.draining.store(true, Ordering::SeqCst);
            sig_server.request_shutdown();
        });
    }

    // 信号处理器就绪后再宣告 READY：入口进程收到就绪行后可立即发送终止信号。
    println!("AGENT_KIT_READY {}", server.local_addr());
    std::io::stdout().flush()?;

    if exit_on_stdin_eof {
        // 入口进程退出（包括被强杀）时，管道关闭，基座随之退出，避免留下孤儿进程。
        let s = server.clone();
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            eprintln!("[serve] entry process gone (stdin closed)");
            s.request_shutdown();
        });
    }
    server.wait_shutdown();

    // 优雅关停：等在途运行与后台异步 delegate 子运行完成（上限 30 秒）。
    let grace = Duration::from_secs(30);
    let deadline = Instant::now() + grace;
    let in_flight = || {
        shutdown.in_flight.load(Ordering::SeqCst) + crate::engine::run_loop::running_async_delegates()
    };
    while in_flight() > 0 && Instant::now() < deadline {
        eprintln!(
            "[serve] draining: {} in-flight run(s) (async delegates: {}), waiting ({}s left)",
            shutdown.in_flight.load(Ordering::SeqCst),
            crate::engine::run_loop::running_async_delegates(),
            (deadline - Instant::now()).as_secs()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    if in_flight() > 0 {
        eprintln!(
            "[serve] grace period expired, {} run(s) still in flight (async delegates: {}), forcing exit",
            shutdown.in_flight.load(Ordering::SeqCst),
            crate::engine::run_loop::running_async_delegates()
        );
    }
    Ok(())
}

/// 处理一条控制连接（由 transport 在握手后交过来）。
pub fn serve_control(stream: crate::engine::transport::tls::Conn, hello: &Envelope, manifest: &Arc<Manifest>, server: &PipelineServer, shutdown: &Arc<ShutdownState>) -> Result<()> {
    let hub = server.control_hub();
    let link = hub.link();
    // hello 原始 payload 里的 session_id 决定是否进入可恢复模式；旧客户端不带，
    // 保持“控制连接断开即退出基座”的原语义。
    let session_id = hello.payload.get("session_id").and_then(Value::as_str);
    let _ = hub.open(session_id);
    hub.spawn_monitor(server.clone());

    // 拆分读/写端：普通 TCP 克隆 socket，Unix TLS 走 split I/O driver；拆分后
    // 读循环不再持写锁，run 线程可并发写回响应/事件（TLS 控制面也并发）。
    // 无法拆分的流退回共享 `Conn` 串行模式（run 在控制循环内同步执行）。
    let (read_conn, serial_reader, writer) = match stream.split_io() {
        Ok((reader, writer)) => (Some(reader), None, SharedWriter::split(writer)),
        Err(conn) => {
            let conn = Arc::new(Mutex::new(conn));
            (None, Some(conn.clone()), SharedWriter::Conn(conn))
        }
    };
    // 本连接的写端：请求响应只回本连接；`link` 的共享写端只用于实时事件推送
    // （重连后事件应发到最新连接）。两者分离避免两条控制连接并发时响应串线。
    let conn_writer = writer.clone();
    let generation = link.bind(writer);

    let result = serve_control_inner(
        &hub, &link, &conn_writer, hello, manifest, server, shutdown, read_conn, serial_reader, session_id,
    );
    link.unbind(generation);
    // 不可恢复会话：保留旧语义，控制连接一断基座立即退出。可恢复会话交给宽限监控。
    if hub.close() {
        server.request_shutdown();
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn serve_control_inner(
    hub: &Arc<ControlHub>,
    link: &Arc<ControlLink>,
    conn_writer: &SharedWriter,
    hello: &Envelope,
    manifest: &Arc<Manifest>,
    server: &PipelineServer,
    shutdown: &Arc<ShutdownState>,
    read_conn: Option<Box<dyn std::io::Read + Send>>,
    serial_reader: Option<Arc<Mutex<crate::engine::transport::tls::Conn>>>,
    session_id: Option<&str>,
) -> Result<()> {
    // 清单里声明的插件先到齐，再装配运行时（Runtime 只装配一次，跨控制连接复用）。
    let names: Vec<String> = manifest.declared_plugins().keys().cloned().collect();
    for m in server.wait_for(&names, Duration::from_millis(manifest.pipeline.connect_timeout_ms)) {
        eprintln!("[control] plugin '{m}' did not connect in time");
    }

    let frontend: Arc<dyn Frontend> = Arc::new(ControlFrontend::from_link(link.clone()));
    let rt = match hub.runtime_or_build(manifest, server, frontend) {
        Ok(rt) => rt,
        Err(e) => {
            let payload = json!({ "accepted": [], "rejected": [], "error": e.to_string() });
            let _ = conn_writer.send(&Envelope::hello_ack(&hello.id, payload));
            // 装配失败是致命错误：即使会话可恢复也不能继续服务。
            server.request_shutdown();
            return Err(e);
        }
    };
    let ack = json!({
        "accepted": [], "rejected": [], "role": "control",
        "session_id": session_id.unwrap_or_default(),
        "resumable": session_id.is_some(),
        "server": {
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": manifest.protocol_version,
            "features": SERVER_FEATURES,
        },
    });
    conn_writer.send(&Envelope::hello_ack(&hello.id, ack))?;
    eprintln!("[control] entry connected (resumable={})", session_id.is_some());

    let result = request_loop(link, conn_writer, read_conn, serial_reader, &rt, server, shutdown);
    match &result {
        Ok(()) => eprintln!("[control] entry disconnected (clean eof)"),
        Err(e) => eprintln!("[control] read failed, dropping entry: {e}"),
    }
    result
}

fn request_loop(
    link: &Arc<ControlLink>,
    conn_writer: &SharedWriter,
    mut read_conn: Option<Box<dyn std::io::Read + Send>>,
    serial_reader: Option<Arc<Mutex<crate::engine::transport::tls::Conn>>>,
    rt: &Runtime,
    server: &PipelineServer,
    shutdown: &Arc<ShutdownState>,
) -> Result<()> {
    let concurrent = read_conn.is_some();
    loop {
        let maybe_req = match &mut read_conn {
            Some(reader) => read_frame(reader)?,
            None => {
                let Some(conn) = &serial_reader else {
                    return Err(AgentError::Pipeline("control connection has no reader".to_string()));
                };
                let mut g = conn.lock().map_err(|_| AgentError::Pipeline("writer poisoned".to_string()))?;
                read_frame(&mut *g)?
            }
        };
        let Some(req) = maybe_req else { return Ok(()) };
        if req.kind != Kind::Request {
            continue;
        }
        let before = rt.bus.mark();
        // 拆分连接：run/resume 在独立线程执行，控制连接继续读帧，支持并发 run
        // 与 `agent.cancel`；串行连接保持同步执行，避免读写锁互等。
        if matches!((req.slot.as_str(), req.method.as_str()), ("agent", "run") | ("agent", "resume")) {
            if concurrent {
                let rt = rt.clone();
                let req = req.clone();
                let link = link.clone();
                let conn_writer = conn_writer.clone();
                let shutdown = shutdown.clone();
                std::thread::spawn(move || {
                    let reply = if req.method == "run" {
                        handle_run(&rt, &link, &req, before, &shutdown)
                    } else {
                        handle_resume(&rt, &link, &req, before, &shutdown)
                    };
                    if rt.bus.truncated_since(before) {
                        eprintln!("[control] event log wrapped past seq {before}: response events are incomplete");
                    }
                    // 响应只回本连接；连接已断时写失败即可，重连后的重放会取缓存。
                    if let Err(e) = conn_writer.send(&reply) {
                        eprintln!("[control] response write failed for {}: {e}", req.id);
                    }
                });
            } else {
                let reply = if req.method == "run" {
                    handle_run(rt, link, &req, before, shutdown)
                } else {
                    handle_resume(rt, link, &req, before, shutdown)
                };
                if rt.bus.truncated_since(before) {
                    eprintln!("[control] event log wrapped past seq {before}: response events are incomplete");
                }
                conn_writer.send(&reply)?;
            }
            continue;
        }
        let (reply, stop) = match (req.slot.as_str(), req.method.as_str()) {
            ("agent", "status") => (handle_status(&req, rt, shutdown), false),
            ("agent", "list_runs") => (handle_list_runs(rt, &req), false),
            ("agent", "attach") => (handle_attach(rt, link, &req), false),
            ("agent", "cancel") => (handle_cancel(rt, &req), false),
            ("agent", "scratch_put") => (handle_scratch_put(rt, &req), false),
            ("agent", "scratch_get") => (handle_scratch_get(rt, &req), false),
            ("agent", "shutdown") => (Envelope::response(&req.id, json!({})), true),
            _ => (Envelope::failure(&req.id, "unsupported", &format!("{}.{}", req.slot, req.method)), false),
        };
        // run/resume 期间产生的事件已作为 event 帧实时推送；响应里再带一份完整集合，
        // 兼容只看响应的旧入口（新入口按 id 匹配响应、跳过事件帧即可）。
        conn_writer.send(&reply)?;
        if stop {
            server.request_shutdown();
            break;
        }
    }
    Ok(())
}

fn str_field<'a>(req: &'a Envelope, key: &str) -> Option<&'a str> {
    req.payload.get(key).and_then(Value::as_str)
}

fn bad_request(req: &Envelope, what: &str) -> Envelope {
    Envelope::failure(&req.id, "bad_request", what)
}

/// 运行结果的线上形状。`events` 是这一次调用期间发布的事件（含子运行）。
pub fn run_response(id: &str, state: &RunState, events: Vec<crate::contracts::Event>) -> Envelope {
    let status = match state.status {
        RunStatus::Running => "running",
        RunStatus::Suspended => "suspended",
        RunStatus::Finished => "finished",
        RunStatus::Failed => "failed",
    };
    Envelope::response(
        id,
        json!({
            "run_id": state.run_id,
            "session_id": state.session_id,
            "status": status,
            "answer": state.answer,
            "steps": state.steps,
            "events": events,
            "resume_token": state.resume_token(),
            "suspended_reason": state.suspended.as_ref().map(|s| s.reason.clone()),
        }),
    )
}

fn response_run_id(env: &Envelope) -> String {
    env.payload.get("run_id").and_then(Value::as_str).unwrap_or("").to_string()
}

/// `agent.run` 的幂等入口：同一请求 id + 相同 payload 只启动一次。
/// 重连后的重放会命中 Existing 并等待原运行结果；不同 payload 复用同一 id 直接拒绝。
/// 响应由调用方写回**本连接**（不是共享 link）：原连接已断时写失败即可，
/// 重连后的重放请求会从缓存取回结果。
fn handle_run(
    rt: &Runtime,
    link: &ControlLink,
    req: &Envelope,
    before: u64,
    shutdown: &Arc<ShutdownState>,
) -> Envelope {
    match link.begin_request(&req.id, payload_hash(&req.payload)) {
        BeginRequest::Existing => {
            return link.wait_request(&req.id).unwrap_or_else(|| {
                Envelope::failure(&req.id, "request_timeout", "duplicate request is still running")
            })
        }
        BeginRequest::Conflict => {
            return Envelope::failure(
                &req.id,
                "duplicate_request",
                "the same request id was used with a different payload",
            )
        }
        BeginRequest::Full => {
            return Envelope::failure(&req.id, "too_many_requests", "control request table is full")
        }
        BeginRequest::New => {}
    }
    let reply = if shutdown.draining.load(Ordering::SeqCst) {
        Envelope::failure(&req.id, "draining", "base is shutting down, not accepting new tasks")
    } else if let Some(input) = str_field(req, "input") {
        shutdown.in_flight.fetch_add(1, Ordering::SeqCst);
        let result = handle_run_inner(rt, req, before, input);
        shutdown.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    } else {
        bad_request(req, "payload.input (string) is required")
    };
    link.finish_request(&req.id, &response_run_id(&reply), reply.clone());
    reply
}

fn handle_run_inner(rt: &Runtime, req: &Envelope, before: u64, input: &str) -> Envelope {
    let roles: Vec<String> = req
        .payload
        .get("roles")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let request = RunRequest {
        input: input.to_string(),
        profile: str_field(req, "profile").map(String::from),
        session_id: str_field(req, "session_id").map(String::from),
        roles,
        parent: None,
        continue_session: req.payload.get("continue_session").and_then(Value::as_bool).unwrap_or(false),
    };
    match run_loop::start(rt, request) {
        Ok(state) => run_response(&req.id, &state, rt.bus.since(before)),
        Err(e) => Envelope::failure(&req.id, "run_failed", &e.to_string()),
    }
}

fn handle_resume(
    rt: &Runtime,
    link: &ControlLink,
    req: &Envelope,
    before: u64,
    shutdown: &Arc<ShutdownState>,
) -> Envelope {
    match link.begin_request(&req.id, payload_hash(&req.payload)) {
        BeginRequest::Existing => {
            return link.wait_request(&req.id).unwrap_or_else(|| {
                Envelope::failure(&req.id, "request_timeout", "duplicate request is still running")
            })
        }
        BeginRequest::Conflict => {
            return Envelope::failure(
                &req.id,
                "duplicate_request",
                "the same request id was used with a different payload",
            )
        }
        BeginRequest::Full => {
            return Envelope::failure(&req.id, "too_many_requests", "control request table is full")
        }
        BeginRequest::New => {}
    }
    shutdown.in_flight.fetch_add(1, Ordering::SeqCst);
    let reply = handle_resume_inner(rt, req, before);
    shutdown.in_flight.fetch_sub(1, Ordering::SeqCst);
    link.finish_request(&req.id, &response_run_id(&reply), reply.clone());
    reply
}

fn handle_resume_inner(rt: &Runtime, req: &Envelope, before: u64) -> Envelope {
    let Some(token) = str_field(req, "resume_token") else {
        return bad_request(req, "payload.resume_token (string) is required");
    };
    let Some(approve) = req.payload.get("approve").and_then(Value::as_bool) else {
        return bad_request(req, "payload.approve (bool) is required");
    };
    match run_loop::resume(rt, token, approve) {
        Ok(state) => run_response(&req.id, &state, rt.bus.since(before)),
        Err(e) => Envelope::failure(&req.id, "resume_failed", &e.to_string()),
    }
}

/// 健康检查：活跃会话数、在途运行数、事件计数、uptime、draining 状态。
fn handle_status(req: &Envelope, rt: &Runtime, shutdown: &Arc<ShutdownState>) -> Envelope {
    let events = rt.bus.len();
    Envelope::response(&req.id, json!({
        "status": if shutdown.draining.load(Ordering::SeqCst) { "draining" } else { "ready" },
        "in_flight": shutdown.in_flight.load(Ordering::SeqCst),
        "events_total": events,
        "uptime_secs": shutdown.started_at.elapsed().as_secs(),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// 列举本基座进程内的全部活跃运行（running/suspended）——多 Agent 寻址的入口。
fn handle_list_runs(rt: &Runtime, req: &Envelope) -> Envelope {
    let runs: Vec<serde_json::Value> = rt
        .run_registry
        .list()
        .iter()
        .map(|r| {
            json!({
                "run_id": r.run_id,
                "profile": r.profile,
                "depth": r.depth,
                "parent_run_id": r.parent_run_id,
                "session_id": r.session_id,
                "status": r.status,
                "steps": r.steps,
                "started_at_ms": r.started_at_ms,
            })
        })
        .collect();
    Envelope::response(&req.id, json!({ "runs": runs }))
}

/// 断线重连：按 `request_id` / `run_id` 返回当前状态，并补发 `last_event_seq` 之后的事件。
/// 非阻塞——运行仍在进行时返回 `status = "running"`，客户端继续重放原请求或轮询。
fn handle_attach(rt: &Runtime, link: &ControlLink, req: &Envelope) -> Envelope {
    let request_id = str_field(req, "request_id").unwrap_or("");
    let requested_run = str_field(req, "run_id").unwrap_or("");
    let last_seq = req.payload.get("last_event_seq").and_then(Value::as_u64).unwrap_or(0);

    // run 在独立线程里登记请求；attach 可能先到，给它一个短窗口而不是误报 not_found。
    if !request_id.is_empty() {
        link.wait_registered(request_id, Duration::from_millis(500));
    }
    let cached = if request_id.is_empty() { None } else { link.cached_request(request_id) };
    let known_request = !request_id.is_empty() && link.has_request(request_id);
    let run_id = if !requested_run.is_empty() {
        requested_run.to_string()
    } else if !request_id.is_empty() {
        link.request_run_id(request_id)
            .or_else(|| cached.as_ref().and_then(|e| e.payload.get("run_id")).and_then(Value::as_str).map(String::from))
            .unwrap_or_default()
    } else {
        cached.as_ref().and_then(|e| e.payload.get("run_id")).and_then(Value::as_str).unwrap_or("").to_string()
    };
    if run_id.is_empty() && cached.is_none() && !known_request {
        return if request_id.is_empty() && requested_run.is_empty() {
            bad_request(req, "payload.request_id or payload.run_id is required")
        } else {
            Envelope::failure(&req.id, "not_found", "unknown request_id/run_id")
        };
    }

    let status = cached
        .as_ref()
        .and_then(|e| e.payload.get("status"))
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            rt.run_registry
                .list()
                .iter()
                .find(|r| !run_id.is_empty() && r.run_id == run_id)
                .map(|r| r.status.clone())
        })
        // 有缓存但没有 status：只可能是失败响应（payload 为 null）。
        .or_else(|| cached.as_ref().filter(|e| e.error.is_some()).map(|_| "failed".to_string()))
        // 请求仍在表里但没有结果：运行中（run_id 可能要到 run_started 事件才知道）。
        .or_else(|| known_request.then(|| "running".to_string()))
        .unwrap_or_else(|| "unknown".to_string());

    let events = replay_events(rt, &run_id, last_seq);
    let result = cached.as_ref().map(|e| e.payload.clone()).unwrap_or(Value::Null);
    let error = cached.as_ref().and_then(|e| e.error.as_ref()).map(|e| {
        json!({ "code": e.code, "message": e.message })
    });
    Envelope::response(
        &req.id,
        json!({
            "request_id": request_id,
            "run_id": run_id,
            "status": status,
            "events": events,
            "truncated": rt.bus.truncated_since(last_seq),
            "result": result,
            "error": error,
        }),
    )
}

/// 事件重放：`last_seq` 之后的事件，按运行树（root + 其 delegate 子运行）过滤。
fn replay_events(rt: &Runtime, root_run_id: &str, last_seq: u64) -> Vec<crate::contracts::Event> {
    let events = rt.bus.since(last_seq);
    if root_run_id.is_empty() {
        return events;
    }
    // 用完整历史建立父→子关系（子运行的 run_started 可能早于 last_seq）。
    let history = rt.bus.history();
    let mut tree = std::collections::HashSet::new();
    tree.insert(root_run_id.to_string());
    loop {
        let before = tree.len();
        for e in &history {
            if let Some(parent) = e.parent_run_id() {
                if tree.contains(parent) {
                    tree.insert(e.run_id().to_string());
                }
            }
        }
        if tree.len() == before {
            break;
        }
    }
    events.into_iter().filter(|e| tree.contains(e.run_id())).collect()
}

fn handle_cancel(rt: &Runtime, req: &Envelope) -> Envelope {
    let Some(run_id) = str_field(req, "run_id") else {
        return bad_request(req, "payload.run_id (string) is required");
    };
    let cancelled = rt.run_registry.cancel(run_id);
    Envelope::response(&req.id, json!({ "cancelled": cancelled, "run_id": run_id }))
}

fn handle_scratch_put(rt: &Runtime, req: &Envelope) -> Envelope {
    let (Some(session), Some(ns)) = (str_field(req, "session_id"), str_field(req, "namespace")) else {
        return bad_request(req, "payload.session_id and payload.namespace (strings) are required");
    };
    let value = req.payload.get("value").cloned().unwrap_or(Value::Null);
    match rt.state.scratch_put(session, ns, value) {
        Ok(()) => Envelope::response(&req.id, json!({})),
        Err(AgentError::Storage(m)) => Envelope::failure(&req.id, "scratch_limit", &m),
        Err(e) => Envelope::failure(&req.id, "scratch_failed", &e.to_string()),
    }
}

fn handle_scratch_get(rt: &Runtime, req: &Envelope) -> Envelope {
    let (Some(session), Some(ns)) = (str_field(req, "session_id"), str_field(req, "namespace")) else {
        return bad_request(req, "payload.session_id and payload.namespace (strings) are required");
    };
    match rt.state.scratch_get(session, ns) {
        Ok(v) => Envelope::response(&req.id, json!({ "value": v })),
        Err(e) => Envelope::failure(&req.id, "scratch_failed", &e.to_string()),
    }
}
