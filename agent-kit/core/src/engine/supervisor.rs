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
//! | `agent` | `shutdown` | 无 | `{}`，随后基座退出 |
//!
//! 控制连接断开即视为入口进程已不在，基座随之退出。

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::contracts::{Approval, ApprovalRequest, EventSource, Frontend, RunState, RunStatus};
use crate::engine::registry::manifest::Manifest;
use crate::engine::registry::Runtime;
use crate::engine::run_loop::{self, RunRequest};
use crate::engine::transport::codec::{read_frame, write_frame};
use crate::engine::transport::{Envelope, Kind, PipelineServer};
use crate::error::{AgentError, Result};

/// 控制连接的共享写端：请求响应与实时事件帧都经它写出，锁保证帧不交错。
/// 控制连接的读写共享句柄：读/写经同一把锁互斥——TLS 连接无法克隆原始 socket，
/// 统一经共享 `Conn` 读写；run 处理期间读不持锁，事件推送仍可实时写帧。
type SharedConn = Arc<Mutex<crate::engine::transport::tls::Conn>>;

/// 控制连接上的前端：无法当场审批，遇到"询问"就让运行挂起，等入口用恢复令牌回复。
/// 事件实时推送：订阅事件总线，把每个事件作为 `event` 帧写到控制连接——
/// 入口在等待 run 响应期间就能看到 llm_delta 等增量，而不是等任务结束。
pub struct ControlFrontend {
    writer: SharedConn,
}

impl ControlFrontend {
    pub fn new(writer: SharedConn) -> Self {
        ControlFrontend { writer }
    }
}

impl Frontend for ControlFrontend {
    fn name(&self) -> &str {
        "control"
    }

    fn attach(&self, source: &dyn EventSource) {
        let writer = self.writer.clone();
        source.subscribe(Box::new(move |e| {
            let payload = serde_json::to_value(e).unwrap_or(Value::Null);
            // 事件帧的 id 为空、payload 即事件本身；旧入口按 id 匹配响应时会跳过它们。
            if let Ok(mut w) = writer.lock() {
                let _ = write_frame(&mut *w, &Envelope::event("", "", payload));
            }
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

    println!("AGENT_KIT_READY {}", server.local_addr());
    std::io::stdout().flush()?;

    // SIGTERM / SIGINT 优雅关停：draining → 等在途运行 → 超时强退。
    let shutdown = Arc::new(ShutdownState::new());
    let sig1_server = server.clone();
    let sig1_shutdown = shutdown.clone();
    let sig2_server = server.clone();
    let sig2_shutdown = shutdown.clone();
    unsafe {
        signal_hook::low_level::register(signal_hook::consts::SIGTERM, move || {
            eprintln!("[serve] SIGTERM: draining, waiting for in-flight runs");
            sig1_shutdown.draining.store(true, Ordering::SeqCst);
            sig1_server.request_shutdown();
        })?;
        signal_hook::low_level::register(signal_hook::consts::SIGINT, move || {
            eprintln!("[serve] SIGINT: draining, waiting for in-flight runs");
            sig2_shutdown.draining.store(true, Ordering::SeqCst);
            sig2_server.request_shutdown();
        })?;
    }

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
    // 读/写共享同一 `Conn`（互斥锁保证帧不交错）：run 处理期间读不持锁，
    // 事件推送线程（ControlFrontend）可实时写帧——普通与 TLS 连接行为一致。
    let writer: SharedConn = Arc::new(Mutex::new(stream));
    // 清单里声明的插件先到齐，再装配运行时。
    let names: Vec<String> = manifest.declared_plugins().keys().cloned().collect();
    for m in server.wait_for(&names, Duration::from_millis(manifest.pipeline.connect_timeout_ms)) {
        eprintln!("[control] plugin '{m}' did not connect in time");
    }

    let rt = match Runtime::build(manifest.as_ref(), Some(server), Arc::new(ControlFrontend::new(writer.clone()))) {
        Ok(rt) => rt,
        Err(e) => {
            let payload = json!({ "accepted": [], "rejected": [], "error": e.to_string() });
            write_frame(&mut *writer.lock().map_err(|_| AgentError::Pipeline("writer poisoned".to_string()))?, &Envelope::hello_ack(&hello.id, payload))?;
            server.request_shutdown();
            return Err(e);
        }
    };
    write_frame(&mut *writer.lock().map_err(|_| AgentError::Pipeline("writer poisoned".to_string()))?, &Envelope::hello_ack(&hello.id, json!({ "accepted": [], "rejected": [], "role": "control" })))?;
    eprintln!("[control] entry connected");

    // 重启恢复：把上次中断的异步子运行转为挂起（可经 agent.resume 续跑）。
    crate::engine::run_loop::recover_interrupted_delegates(&rt);

    let result = request_loop(&writer, &rt, server, &writer, shutdown);
    match &result {
        Ok(()) => eprintln!("[control] entry disconnected (clean eof)"),
        Err(e) => eprintln!("[control] read failed, dropping entry: {e}"),
    }
    eprintln!("[control] shutting down base");
    server.request_shutdown();
    result
}

fn request_loop(stream: &SharedConn, rt: &Runtime, server: &PipelineServer, writer: &SharedConn, shutdown: &Arc<ShutdownState>) -> Result<()> {
    loop {
        let maybe_req = {
            let mut g = stream.lock().map_err(|_| AgentError::Pipeline("writer poisoned".to_string()))?;
            read_frame(&mut *g)?
        };
        let Some(req) = maybe_req else { return Ok(()) };
        if req.kind != Kind::Request {
            continue;
        }
        let before = rt.bus.mark();
        let (reply, stop) = match (req.slot.as_str(), req.method.as_str()) {
            ("agent", "run") => (handle_run(rt, &req, before, shutdown), false),
            ("agent", "resume") => (handle_resume(rt, &req, before, shutdown), false),
            ("agent", "status") => (handle_status(&req, rt, shutdown), false),
            ("agent", "list_runs") => (handle_list_runs(rt, &req), false),
            ("agent", "scratch_put") => (handle_scratch_put(rt, &req), false),
            ("agent", "scratch_get") => (handle_scratch_get(rt, &req), false),
            ("agent", "shutdown") => (Envelope::response(&req.id, json!({})), true),
            _ => (Envelope::failure(&req.id, "unsupported", &format!("{}.{}", req.slot, req.method)), false),
        };
        // run/resume 期间产生的事件已作为 event 帧实时推送；响应里再带一份完整集合，
        // 兼容只看响应的旧入口（新入口按 id 匹配响应、跳过事件帧即可）。
        if rt.bus.truncated_since(before) {
            eprintln!("[control] event log wrapped past seq {before}: response events are incomplete");
        }
        write_frame(&mut *writer.lock().map_err(|_| AgentError::Pipeline("writer poisoned".to_string()))?, &reply)?;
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

fn handle_run(rt: &Runtime, req: &Envelope, before: u64, shutdown: &Arc<ShutdownState>) -> Envelope {
    if shutdown.draining.load(Ordering::SeqCst) {
        return Envelope::failure(&req.id, "draining", "base is shutting down, not accepting new tasks");
    }
    let Some(input) = str_field(req, "input") else {
        return bad_request(req, "payload.input (string) is required");
    };
    shutdown.in_flight.fetch_add(1, Ordering::SeqCst);
    let result = handle_run_inner(rt, req, before, input);
    shutdown.in_flight.fetch_sub(1, Ordering::SeqCst);
    result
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
    };
    match run_loop::start(rt, request) {
        Ok(state) => run_response(&req.id, &state, rt.bus.since(before)),
        Err(e) => Envelope::failure(&req.id, "run_failed", &e.to_string()),
    }
}

fn handle_resume(rt: &Runtime, req: &Envelope, before: u64, shutdown: &Arc<ShutdownState>) -> Envelope {
    shutdown.in_flight.fetch_add(1, Ordering::SeqCst);
    let result = handle_resume_inner(rt, req, before);
    shutdown.in_flight.fetch_sub(1, Ordering::SeqCst);
    result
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
