//! Prometheus /metrics 端点：在独立端口暴露核心指标。
//!
//! 基座启动时如果设置了环境变量 `AGENT_KIT_METRICS_PORT`（优先）或 manifest 的
//! `pipeline.metrics_port`，在后台线程启动一个简单 HTTP 服务器（监听 127.0.0.1）。
//! 格式为 Prometheus text exposition format。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 全局指标计数器（基座进程唯一实例）。
#[derive(Default)]
pub struct Metrics {
    pub runs_total: AtomicU64,
    pub runs_failed: AtomicU64,
    pub runs_suspended: AtomicU64,
    pub llm_calls_total: AtomicU64,
    pub llm_tokens_total: AtomicU64,
    pub llm_cost_micros_total: AtomicU64,
    pub tool_calls_total: AtomicU64,
    pub tool_errors_total: AtomicU64,
    pub pipeline_messages_total: AtomicU64,
    pub events_published_total: AtomicU64,
    pub tracer_dropped_total: AtomicU64,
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
    SHARED.get_or_init(Metrics::new).clone()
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
        m("agent_kit_llm_cost_micros_total", "Total LLM cost in micro-USD (requires profile.pricing)", "counter", self.llm_cost_micros_total.load(Ordering::Relaxed));
        m("agent_kit_tool_calls_total", "Total tool calls", "counter", self.tool_calls_total.load(Ordering::Relaxed));
        m("agent_kit_tool_errors_total", "Total tool errors", "counter", self.tool_errors_total.load(Ordering::Relaxed));
        m("agent_kit_pipeline_messages_total", "Total pipeline messages", "counter", self.pipeline_messages_total.load(Ordering::Relaxed));
        m("agent_kit_events_published_total", "Total events published", "counter", self.events_published_total.load(Ordering::Relaxed));
        m("agent_kit_tracer_dropped_total", "Total tracer spans dropped because the async queue was full", "counter", self.tracer_dropped_total.load(Ordering::Relaxed));
        m("agent_kit_connections_active", "Active connections", "gauge", self.connections_active.load(Ordering::Relaxed));
        m("agent_kit_in_flight", "In-flight runs", "gauge", self.in_flight.load(Ordering::Relaxed));
        out
    }
}

/// Prometheus 抓取端点的最小 HTTP 语义：`GET /metrics` 返回指标、`GET /healthz`
/// 返回 200（容器探活——比"进程在"更强的服务可用信号）；其他路径 404、非 GET 405。
pub fn http_response(request: &str, body: &str) -> String {
    let mut parts = request.lines().next().unwrap_or("").split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
    if method != "GET" {
        return "HTTP/1.1 405 Method Not Allowed\r\nAllow: GET\r\nContent-Length: 0\r\n\r\n".to_string();
    }
    if path == "/healthz" {
        return "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok".to_string();
    }
    if path != "/metrics" {
        return "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string();
    }
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
}

/// `/metrics` 与 `/healthz` 的并发连接上限与读写超时（防 Slowloris 与线程耗尽）。
const MAX_METRICS_CONNS: usize = 32;
const METRICS_IO_TIMEOUT: Duration = Duration::from_secs(2);

struct ActiveConnGuard(Arc<AtomicUsize>);
impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 启动 /metrics HTTP 端点（后台线程）。`bind` 缺省 127.0.0.1——指标无认证，
/// 只在容器内部网络被抓取时才设 `AGENT_KIT_METRICS_BIND=0.0.0.0`（且不要把
/// 端口发布到宿主机）。
pub fn start_metrics_server(metrics: Arc<Metrics>, bind: &str, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind((bind, port))?;
    eprintln!("[metrics] listening on {bind}:{port}/metrics");
    let active = Arc::new(AtomicUsize::new(0));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            if active.fetch_add(1, Ordering::Relaxed) >= MAX_METRICS_CONNS {
                active.fetch_sub(1, Ordering::Relaxed);
                let _ = stream.set_write_timeout(Some(METRICS_IO_TIMEOUT));
                let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            let guard = ActiveConnGuard(active.clone());
            let metrics = metrics.clone();
            let _ = std::thread::Builder::new()
                .name("agentkit-metrics".to_string())
                .spawn(move || {
                    let _guard = guard;
                    let _ = stream.set_read_timeout(Some(METRICS_IO_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(METRICS_IO_TIMEOUT));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let resp = http_response(&request, &metrics.render());
                    let _ = stream.write_all(resp.as_bytes());
                });
        }
    });
    Ok(())
}

#[cfg(test)]
mod http_tests {
    use super::http_response;

    #[test]
    fn only_get_metrics_returns_200() {
        assert!(http_response("GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n", "m").starts_with("HTTP/1.1 200"));
        assert!(http_response("GET /favicon.ico HTTP/1.1\r\n\r\n", "m").starts_with("HTTP/1.1 404"));
        assert!(http_response("POST /metrics HTTP/1.1\r\n\r\n", "m").starts_with("HTTP/1.1 405"));
        // 查询串不影响路径判定
        assert!(http_response("GET /metrics?x=1 HTTP/1.1\r\n\r\n", "m").starts_with("HTTP/1.1 200"));
        // /healthz 探活端点
        assert!(http_response("GET /healthz HTTP/1.1\r\n\r\n", "m").starts_with("HTTP/1.1 200"));
        assert!(http_response("GET /healthz HTTP/1.1\r\n\r\n", "m").ends_with("ok"));
        assert!(http_response("POST /healthz HTTP/1.1\r\n\r\n", "m").starts_with("HTTP/1.1 405"));
    }
}
