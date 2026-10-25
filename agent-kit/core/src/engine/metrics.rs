//! Prometheus /metrics 端点：在独立端口暴露核心指标。
//!
//! 基座启动时如果设置了环境变量 `AGENT_KIT_METRICS_PORT`（或 manifest 的
//! `pipeline.metrics_port`），在后台线程启动一个简单 HTTP 服务器。
//! 格式为 Prometheus text exposition format。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// 全局指标计数器（基座进程唯一实例）。
#[derive(Default)]
pub struct Metrics {
    pub runs_total: AtomicU64,
    pub runs_failed: AtomicU64,
    pub runs_suspended: AtomicU64,
    pub llm_calls_total: AtomicU64,
    pub llm_tokens_total: AtomicU64,
    pub tool_calls_total: AtomicU64,
    pub tool_errors_total: AtomicU64,
    pub pipeline_messages_total: AtomicU64,
    pub events_published_total: AtomicU64,
    pub connections_active: AtomicU64,
    pub in_flight: AtomicU64,
}

impl Metrics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

/// 进程级共享指标实例:serve_base 的 HTTP 端点与 Runtime 的计数写入同一份。
pub static SHARED: std::sync::OnceLock<Arc<Metrics>> = std::sync::OnceLock::new();

pub fn shared_metrics() -> Arc<Metrics> {
    SHARED.get_or_init(|| Metrics::new()).clone()
}

impl Metrics {

    fn render(&self) -> String {
        let mut out = String::new();
        let mut m = |name: &str, help: &str, ty: &str, val: u64| {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} {ty}\n{name} {val}\n"
            ));
        };
        m("agent_kit_runs_total", "Total runs started", "counter", self.runs_total.load(Ordering::Relaxed));
        m("agent_kit_runs_failed_total", "Total failed runs", "counter", self.runs_failed.load(Ordering::Relaxed));
        m("agent_kit_runs_suspended_total", "Total suspended runs", "counter", self.runs_suspended.load(Ordering::Relaxed));
        m("agent_kit_llm_calls_total", "Total LLM calls", "counter", self.llm_calls_total.load(Ordering::Relaxed));
        m("agent_kit_llm_tokens_total", "Total tokens consumed", "counter", self.llm_tokens_total.load(Ordering::Relaxed));
        m("agent_kit_tool_calls_total", "Total tool calls", "counter", self.tool_calls_total.load(Ordering::Relaxed));
        m("agent_kit_tool_errors_total", "Total tool errors", "counter", self.tool_errors_total.load(Ordering::Relaxed));
        m("agent_kit_pipeline_messages_total", "Total pipeline messages", "counter", self.pipeline_messages_total.load(Ordering::Relaxed));
        m("agent_kit_events_published_total", "Total events published", "counter", self.events_published_total.load(Ordering::Relaxed));
        m("agent_kit_connections_active", "Active connections", "gauge", self.connections_active.load(Ordering::Relaxed));
        m("agent_kit_in_flight", "In-flight runs", "gauge", self.in_flight.load(Ordering::Relaxed));
        out
    }
}

/// 启动 /metrics HTTP 端点（后台线程）。
pub fn start_metrics_server(metrics: Arc<Metrics>, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    eprintln!("[metrics] listening on 127.0.0.1:{port}/metrics");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let metrics = metrics.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = metrics.render();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });
    Ok(())
}
