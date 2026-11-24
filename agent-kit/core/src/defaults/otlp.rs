//! OpenTelemetry OTLP/HTTP JSON 导出（tracer 槽位内置实现 `otlp`）。
//!
//! 目标：把引擎 `Tracer::span` 的 plan / llm / tool 跨度导出到 OTLP collector。
//! 设计取舍：
//! - **HTTP/JSON + `http://`**：不引入 HTTP/TLS 客户端依赖；生产由本地 OTel
//!   Collector 接收（collector 再走 TLS/批量到后端），这是 sidecar 的常见部署。
//! - **后台批量、非阻塞**：`span()` 只做 `try_send`；队列满丢弃（tracing 尽力而为），
//!   绝不让 collector 故障反压运行热路径。
//! - trace/span id 由 `trace_id` / `run_id` + call 信息经 SHA-256 派生（OTLP 要求
//!   16/8 字节 hex）；不依赖随机数源。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::contracts::{CallCtx, Tracer};

const QUEUE: usize = 1024;
const BATCH_MAX: usize = 128;
const BATCH_WAIT: Duration = Duration::from_millis(200);
const HTTP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
struct Span {
    name: String,
    kind: u8,
    trace_id: String,
    span_id: String,
    start_ns: u128,
    end_ns: u128,
    attributes: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct Endpoint {
    host: String,
    port: u16,
    path: String,
}

pub struct OtlpTracer {
    tx: SyncSender<Span>,
    dropped: Arc<AtomicBool>,
}

impl OtlpTracer {
    /// 显式 endpoint（测试/嵌入用）：`http://host[:port][/v1/traces]`。
    pub fn new(
        endpoint: &str,
        service: &str,
        headers: Vec<(String, String)>,
    ) -> Result<Self, String> {
        let ep = parse_endpoint(endpoint)?;
        let service = service.to_string();
        let (tx, rx) = sync_channel::<Span>(QUEUE);
        let dropped = Arc::new(AtomicBool::new(false));
        std::thread::Builder::new()
            .name("otlp-exporter".into())
            .spawn(move || {
                let mut warned = false;
                while let Ok(first) = rx.recv() {
                    let mut batch = vec![first];
                    while batch.len() < BATCH_MAX {
                        match rx.recv_timeout(BATCH_WAIT) {
                            Ok(s) => batch.push(s),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    if let Err(e) = post(&ep, &service, &headers, &batch) {
                        if !warned {
                            crate::elog!("[otlp] export failed (will keep retrying silently): {e}");
                            warned = true;
                        }
                    }
                }
            })
            .map_err(|e| format!("cannot start otlp exporter thread: {e}"))?;
        Ok(OtlpTracer { tx, dropped })
    }

    /// 环境变量：
    /// - `OTEL_EXPORTER_OTLP_ENDPOINT`（缺省 `http://127.0.0.1:4318`）
    /// - `OTEL_SERVICE_NAME`（缺省 `agent-kit`）
    /// - `OTEL_EXPORTER_OTLP_HEADERS`（`k=v,k2=v2`，可选）
    pub fn from_env() -> Result<Self, String> {
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
            .unwrap_or_else(|_| "http://127.0.0.1:4318".to_string());
        let service =
            std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "agent-kit".to_string());
        let headers = std::env::var("OTEL_EXPORTER_OTLP_HEADERS")
            .ok()
            .map(|s| {
                s.split(',')
                    .filter_map(|kv| kv.split_once('='))
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .filter(|(k, v)| {
                        !k.is_empty()
                            && !k.contains([':', '\r', '\n'])
                            && !k.chars().any(char::is_whitespace)
                            && !v.contains(['\r', '\n'])
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Self::new(&endpoint, &service, headers)
    }
}

impl Tracer for OtlpTracer {
    fn span(&self, ctx: &CallCtx, name: &str, detail: &str) {
        let now = now_ns();
        let trace_seed = if ctx.trace_id.is_empty() {
            ctx.run_id.as_str()
        } else {
            ctx.trace_id.as_str()
        };
        let span_seed = format!(
            "{}:{}:{}:{}:{}",
            ctx.run_id,
            ctx.call_id,
            name,
            now,
            detail.len()
        );
        let mut attributes = vec![
            ("agent_kit.operation.name".into(), name.to_string()),
            ("agent_kit.detail".into(), detail.to_string()),
            ("agent_kit.run_id".into(), ctx.run_id.clone()),
            ("agent_kit.session_id".into(), ctx.session_id.clone()),
            ("agent_kit.trace_id".into(), ctx.trace_id.clone()),
        ];
        // 对齐 GenAI 语义约定（可见部分）：LLM 调用是 chat、工具执行是 execute_tool；
        // provider/tool 名从 detail 的前缀键值解析，拿不到就不写，避免伪造属性。
        match name {
            "llm" => {
                attributes.push(("gen_ai.operation.name".into(), "chat".into()));
                if let Some(provider) = detail
                    .split_whitespace()
                    .find_map(|p| p.strip_prefix("provider="))
                {
                    attributes.push(("gen_ai.provider.name".into(), provider.to_string()));
                }
            }
            "tool" => {
                attributes.push(("gen_ai.operation.name".into(), "execute_tool".into()));
                if let Some(tool) = detail.split_whitespace().next().filter(|s| !s.is_empty()) {
                    attributes.push(("gen_ai.tool.name".into(), tool.to_string()));
                }
            }
            _ => {}
        }
        let span = Span {
            name: name.to_string(),
            kind: if name == "llm" { 3 } else { 1 }, // 3=CLIENT（调用模型 provider）, 1=INTERNAL
            trace_id: hex_prefix(trace_seed.as_bytes(), 16),
            span_id: hex_prefix(span_seed.as_bytes(), 8),
            start_ns: now,
            end_ns: now,
            attributes,
        };
        if self.tx.try_send(span).is_err() && !self.dropped.swap(true, Ordering::Relaxed) {
            crate::elog!("[otlp] export queue full or exporter stopped; dropping spans");
        }
    }
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn hex_prefix(bytes: &[u8], n: usize) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let take = n.min(digest.as_ref().len());
    let mut out = String::with_capacity(take * 2);
    for b in &digest.as_ref()[..take] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn parse_endpoint(raw: &str) -> Result<Endpoint, String> {
    let rest = raw.strip_prefix("http://").ok_or_else(|| {
        format!(
            "OTLP endpoint '{raw}' must be http:// (HTTPS is terminated by the local collector)"
        )
    })?;
    let (authority, path) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return Err(format!("OTLP endpoint '{raw}' has no host"));
    }
    if authority.chars().any(|c| c.is_whitespace() || c == '\r' || c == '\n')
        || path.chars().any(|c| c.is_whitespace() || c == '\r' || c == '\n')
    {
        return Err(format!("OTLP endpoint '{raw}' contains whitespace/CRLF"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() => {
            let port = p
                .parse::<u16>()
                .map_err(|_| format!("invalid OTLP port in '{raw}'"))?;
            (h.to_string(), port)
        }
        _ => (authority.to_string(), 80),
    };
    let path = if path.is_empty() || path == "/" {
        "/v1/traces".to_string()
    } else if path.ends_with("/v1/traces") || path.ends_with("/v1/traces/") {
        path.trim_end_matches('/').to_string()
    } else {
        format!("{}/v1/traces", path.trim_end_matches('/'))
    };
    Ok(Endpoint { host, port, path })
}

fn post(
    ep: &Endpoint,
    service: &str,
    headers: &[(String, String)],
    spans: &[Span],
) -> Result<(), String> {
    let span_values: Vec<Value> = spans
        .iter()
        .map(|s| {
            json!({
                "traceId": s.trace_id,
                "spanId": s.span_id,
                "name": s.name,
                "kind": s.kind,
                "startTimeUnixNano": s.start_ns.to_string(),
                "endTimeUnixNano": s.end_ns.to_string(),
                "attributes": s.attributes.iter().map(|(k, v)| json!({
                    "key": k,
                    "value": { "stringValue": v }
                })).collect::<Vec<_>>(),
                "status": { "code": 0 }
            })
        })
        .collect();
    let payload = json!({
        "resourceSpans": [{
            "resource": { "attributes": [
                { "key": "service.name", "value": { "stringValue": service } },
                { "key": "telemetry.sdk.name", "value": { "stringValue": "agent-kit" } }
            ]},
            "scopeSpans": [{
                "scope": { "name": "agent-kit", "version": env!("CARGO_PKG_VERSION") },
                "spans": span_values
            }]
        }]
    });
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    use std::net::ToSocketAddrs;
    let addr = format!("{}:{}", ep.host, ep.port);
    let mut last_err = None;
    let mut stream = None;
    for sa in addr
        .to_socket_addrs()
        .map_err(|e| format!("resolve {addr}: {e}"))?
    {
        match TcpStream::connect_timeout(&sa, HTTP_TIMEOUT) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = stream.ok_or_else(|| {
        format!(
            "connect {addr}: {}",
            last_err.map(|e| e.to_string()).unwrap_or_else(|| "no address".to_string())
        )
    })?;
    stream
        .set_write_timeout(Some(HTTP_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(HTTP_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let host_header = if ep.port == 80 {
        ep.host.clone()
    } else {
        format!("{}:{}", ep.host, ep.port)
    };
    let mut req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        ep.path,
        host_header,
        body.len()
    );
    for (k, v) in headers {
        // 传输层保留头不允许被环境变量覆盖（否则可造成重复 Content-Length/Host）。
        if matches!(
            k.to_ascii_lowercase().as_str(),
            "host" | "content-length" | "connection" | "content-type"
        ) {
            continue;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write header: {e}"))?;
    stream
        .write_all(&body)
        .map_err(|e| format!("write body: {e}"))?;
    // 响应可能分片到达：读到首个 CRLF（状态行）为止，最多 512 字节。
    let mut head = Vec::with_capacity(128);
    let mut chunk = [0u8; 128];
    while !head.windows(2).any(|w| w == b"\r\n") && head.len() < 512 {
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("read response: {e}"))?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..n]);
    }
    let status = String::from_utf8_lossy(&head);
    let status_line = status.lines().next().unwrap_or("?");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&code) {
        return Err(format!("collector returned {status_line}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn exports_span_as_otlp_json() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]);
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: "))
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + len {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&buf).to_string();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            text
        });
        let tracer = OtlpTracer::new(
            &format!("http://127.0.0.1:{port}"),
            "agent-kit-test",
            vec![],
        )
        .unwrap();
        let ctx = CallCtx {
            session_id: "s-1".into(),
            run_id: "r-1".into(),
            call_id: "c-1".into(),
            trace_id: "trace-1".into(),
            roles: vec![],
        };
        tracer.span(&ctx, "tool", "clock is_error=false");
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/traces HTTP/1.1"), "{request}");
        assert!(request.contains("\"service.name\""), "{request}");
        assert!(
            request.contains("\"stringValue\":\"agent-kit-test\""),
            "{request}"
        );
        assert!(request.contains("\"name\":\"tool\""), "{request}");
        assert!(request.contains("\"traceId\":\""), "{request}");
        assert_eq!(request.matches("\"traceId\":\"").count(), 1);
        // GenAI 语义约定：工具执行 = execute_tool + 工具名
        assert!(
            request.contains("\"key\":\"gen_ai.operation.name\""),
            "{request}"
        );
        assert!(
            request.contains("\"stringValue\":\"execute_tool\""),
            "{request}"
        );
        assert!(
            request.contains("\"key\":\"gen_ai.tool.name\""),
            "{request}"
        );
        assert!(request.contains("\"stringValue\":\"clock\""), "{request}");
        assert!(request.contains("\"kind\":1"), "{request}");
    }

    #[test]
    fn endpoint_parsing_paths_and_ports() {
        let a = parse_endpoint("http://localhost:4318").unwrap();
        assert_eq!(
            (a.host.as_str(), a.port, a.path.as_str()),
            ("localhost", 4318, "/v1/traces")
        );
        let b = parse_endpoint("http://collector:4318/v1/traces").unwrap();
        assert_eq!(b.path, "/v1/traces");
        let c = parse_endpoint("http://collector/base").unwrap();
        assert_eq!(c.path, "/base/v1/traces");
        assert!(parse_endpoint("https://collector").is_err());
    }
}
