//! MCP Streamable HTTP 传输（2025-03-26）：POST JSON-RPC，响应可以是
//! `application/json` 或 `text/event-stream`（SSE）；支持 `Mcp-Session-Id`。
//!
//! 取舍：
//! - **每次请求一条连接**（`Connection: close`）：实现简单、工具调用天然并发；
//!   代价是 TLS 握手/连接开销，后续可加连接池。
//! - **HTTPS 使用 webpki 根证书** + 可选 `ca_pem`（私有 CA / 企业 MITM）。
//! - 不做 server→client 的独立 GET SSE 通道（sampling/elicitation/日志推送不接）；
//!   工具调用所需的请求/响应与 `notifications/*` 完整支持。

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use rustls::pki_types::pem::PemObject;

use crate::error::{AgentError, Result};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_SSE_EVENTS: usize = 100_000;

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

#[derive(Debug, Clone)]
pub(crate) struct HttpEndpoint {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// path + query，至少 "/"
    pub path: String,
}

impl HttpEndpoint {
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        let (tls, rest) = if let Some(r) = raw.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = raw.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(format!("MCP url '{raw}' must start with http:// or https://"));
        };
        if rest.is_empty() || rest.starts_with('/') {
            return Err(format!("MCP url '{raw}' has no host"));
        }
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_string()),
        };
        if authority.contains('@') {
            return Err(format!("MCP url '{raw}' must not embed credentials (use bearer_token_env)"));
        }
        if authority.is_empty() || authority.chars().any(|c| c.is_whitespace() || c == '\r' || c == '\n') {
            return Err(format!("MCP url '{raw}' has an invalid host"));
        }
        if path.chars().any(|c| c.is_whitespace() || c == '\r' || c == '\n') {
            return Err(format!("MCP url '{raw}' has whitespace/CRLF in path"));
        }
        let (host, port) = parse_authority(authority, tls, raw)?;
        Ok(HttpEndpoint { tls, host, port, path })
    }

    pub fn authority(&self) -> String {
        if self.port == if self.tls { 443 } else { 80 } {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn is_loopback(&self) -> bool {
        let h = self.host.trim_matches(['[', ']']);
        if h.eq_ignore_ascii_case("localhost") {
            return true;
        }
        // 不能按字符串前缀判断：`127.0.0.1.evil.com` 不是 loopback。
        h.parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
    }
}

fn parse_authority(authority: &str, tls: bool, raw: &str) -> std::result::Result<(String, u16), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6: [::1]:443
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| format!("MCP url '{raw}' has an unterminated IPv6 host"))?;
        let port = match tail.strip_prefix(':') {
            Some(p) if !p.is_empty() => p.parse::<u16>().map_err(|_| format!("MCP url '{raw}' has an invalid port"))?,
            Some(_) => return Err(format!("MCP url '{raw}' has an empty port")),
            None => if tls { 443 } else { 80 },
        };
        return Ok((format!("[{host}]"), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() => {
            let port = p.parse::<u16>().map_err(|_| format!("MCP url '{raw}' has an invalid port"))?;
            Ok((h.to_string(), port))
        }
        Some(_) => Err(format!("MCP url '{raw}' has an invalid authority")),
        None => Ok((authority.to_string(), if tls { 443 } else { 80 })),
    }
}

struct HttpResponseHead {
    status: u16,
    headers: BTreeMap<String, String>,
}

pub(crate) struct HttpConn {
    endpoint: HttpEndpoint,
    headers: Vec<(String, String)>,
    /// 构造期构建并复用 TLS ClientConfig（避免每次 HTTPS 请求重复克隆 ~140 份 webpki 根证书并启用 session resumption）。
    tls_cfg: Option<Arc<rustls::ClientConfig>>,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    seq: AtomicU64,
    timeout: Duration,
}

impl HttpConn {
    pub fn new(
        url: &str,
        custom_headers: &BTreeMap<String, String>,
        bearer_token_env: Option<&str>,
        ca_pem: Option<String>,
        timeout: Duration,
    ) -> Result<Self> {
        let endpoint = HttpEndpoint::parse(url).map_err(AgentError::Manifest)?;
        let mut headers = Vec::new();
        for (k, v) in custom_headers {
            if k.is_empty() || k.contains([':', '\r', '\n']) || v.contains(['\r', '\n']) {
                return Err(AgentError::Manifest(format!("tools.mcp: invalid HTTP header name/value for '{k}'")));
            }
            if k.eq_ignore_ascii_case("authorization") {
                // bearer_token_env 优先，避免配置里混入明文字面 token 时重复授权头。
                if bearer_token_env.is_some() {
                    continue;
                }
            }
            headers.push((k.clone(), v.clone()));
        }
        if let Some(env_name) = bearer_token_env {
            if env_name.trim().is_empty() {
                return Err(AgentError::Manifest("tools.mcp: config.bearer_token_env must not be empty".to_string()));
            }
            let token = std::env::var(env_name)
                .map_err(|_| AgentError::Manifest(format!("tools.mcp: bearer token env '{env_name}' is not set")))?;
            let token = token.trim();
            if token.is_empty() {
                return Err(AgentError::Manifest(format!("tools.mcp: bearer token env '{env_name}' is empty")));
            }
            if token.contains(['\r', '\n']) {
                return Err(AgentError::Manifest(format!(
                    "tools.mcp: bearer token env '{env_name}' contains CR/LF (header injection refused)"
                )));
            }
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        let has_auth = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("authorization") && !v.trim().is_empty()
        });
        if !endpoint.is_loopback() && (!endpoint.tls || !has_auth) {
            return Err(AgentError::Manifest(
                "tools.mcp: non-loopback MCP servers require https:// + bearer token/Authorization".to_string(),
            ));
        }
        let tls_cfg = if endpoint.tls {
            Some(tls_config(ca_pem.as_deref()).map_err(AgentError::Manifest)?)
        } else {
            None
        };
        Ok(HttpConn {
            endpoint,
            headers,
            tls_cfg,
            session: Mutex::new(None),
            protocol: Mutex::new(None),
            seq: AtomicU64::new(0),
            timeout,
        })
    }

    pub fn send_with_timeout(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let body = serde_json::to_vec(&msg)?;
        let (status, head, value) = self.post(&body, Some(id), timeout.max(Duration::from_millis(1)))?;
        if method == "initialize" {
            if let Some(sid) = head.headers.get("mcp-session-id") {
                if let Ok(mut s) = self.session.lock() { *s = Some(sid.clone()); }
            }
            if let Some(v) = value.get("protocolVersion").and_then(Value::as_str) {
                if let Ok(mut p) = self.protocol.lock() { *p = Some(v.to_string()); }
            }
        }
        if let Some(err) = value.get("__mcp_error").and_then(Value::as_str) {
            return Err(AgentError::Pipeline(err.to_string()));
        }
        if !(200..300).contains(&status) {
            return Err(AgentError::Pipeline(format!("MCP HTTP {status}: {}", body_preview(&value))));
        }
        Ok(value)
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let body = serde_json::to_vec(&msg)?;
        let (status, _, value) = self.post(&body, None, self.timeout)?;
        if let Some(err) = value.get("__mcp_error").and_then(Value::as_str) {
            return Err(AgentError::Pipeline(err.to_string()));
        }
        if !(200..300).contains(&status) {
            return Err(AgentError::Pipeline(format!("MCP HTTP notification rejected with {status}")));
        }
        Ok(())
    }

    fn post(&self, body: &[u8], want_id: Option<u64>, timeout: Duration) -> Result<(u16, HttpResponseHead, Value)> {
        let mut stream = connect(&self.endpoint, self.tls_cfg.as_ref(), timeout)?;
        let session = self.session.lock().ok().and_then(|s| s.clone());
        let protocol = self.protocol.lock().ok().and_then(|p| p.clone());
        let mut req = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.endpoint.path,
            self.endpoint.authority(),
            body.len()
        );
        if let Some(sid) = &session {
            req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        if let Some(v) = &protocol {
            req.push_str(&format!("MCP-Protocol-Version: {v}\r\n"));
        }
        for (k, v) in &self.headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        // 单缓冲合并请求头与请求体一次写出。
        let mut wire = Vec::with_capacity(req.len() + body.len());
        wire.extend_from_slice(req.as_bytes());
        wire.extend_from_slice(body);
        stream.write_all(&wire).map_err(|e| AgentError::Pipeline(format!("MCP HTTP write failed: {e}")))?;

        let mut reader = BufReader::new(stream);
        let head = read_head(&mut reader)?;
        let content_type = head.headers.get("content-type").cloned().unwrap_or_default();
        if head.status == 202 || head.status == 204 {
            return Ok((head.status, head, Value::Null));
        }
        let chunked = head
            .headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let mut body: Box<dyn BufRead> = if chunked {
            Box::new(BufReader::new(Dechunked::new(reader)))
        } else {
            Box::new(reader)
        };
        if !(200..300).contains(&head.status) {
            let err_body = read_body_content(&mut *body, &head.headers, chunked)?;
            return Err(AgentError::Pipeline(format!(
                "MCP HTTP {}: {}",
                head.status,
                String::from_utf8_lossy(&err_body[..err_body.len().min(512)]).trim()
            )));
        }
        if content_type.to_ascii_lowercase().contains("text/event-stream") {
            let id = want_id.ok_or_else(|| AgentError::Pipeline("MCP HTTP notification can't be an SSE stream".to_string()))?;
            let value = read_sse_response(&mut *body, id)?;
            Ok((head.status, head, value))
        } else {
            let raw = read_body_content(&mut *body, &head.headers, chunked)?;
            if raw.is_empty() && want_id.is_none() {
                return Ok((head.status, head, Value::Null));
            }
            let value: Value = serde_json::from_slice(&raw)
                .map_err(|e| AgentError::Pipeline(format!("MCP HTTP invalid JSON response: {e}")))?;
            let value = pick_response(value, want_id);
            Ok((head.status, head, value))
        }
    }
}

fn connect(
    endpoint: &HttpEndpoint,
    tls_cfg: Option<&Arc<rustls::ClientConfig>>,
    timeout: Duration,
) -> Result<Box<dyn ReadWrite>> {
    use std::net::ToSocketAddrs;
    let addr = format!("{}:{}", endpoint.host, endpoint.port);
    let connect_timeout = timeout.min(Duration::from_secs(30));
    let mut last_err = None;
    let mut stream = None;
    for sa in addr
        .to_socket_addrs()
        .map_err(|e| AgentError::Pipeline(format!("MCP HTTP resolve {addr}: {e}")))?
    {
        match TcpStream::connect_timeout(&sa, connect_timeout) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let stream = stream.ok_or_else(|| {
        AgentError::Pipeline(format!(
            "MCP HTTP connect {addr}: {}",
            last_err.map(|e| e.to_string()).unwrap_or_else(|| "no address".to_string())
        ))
    })?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(timeout)).map_err(|e| AgentError::Pipeline(e.to_string()))?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| AgentError::Pipeline(e.to_string()))?;
    if !endpoint.tls {
        return Ok(Box::new(stream));
    }
    let cfg = tls_cfg
        .cloned()
        .ok_or_else(|| AgentError::Pipeline("MCP HTTP missing TLS config".to_string()))?;
    let server = rustls::pki_types::ServerName::try_from(endpoint.host.trim_matches(['[', ']']).to_string())
        .map_err(|e| AgentError::Pipeline(format!("MCP HTTP invalid TLS server name: {e}")))?;
    let conn = rustls::ClientConnection::new(cfg, server)
        .map_err(|e| AgentError::Pipeline(format!("MCP HTTP TLS init failed: {e}")))?;
    Ok(Box::new(rustls::StreamOwned::new(conn, stream)))
}

fn tls_config(ca_pem: Option<&str>) -> std::result::Result<Arc<rustls::ClientConfig>, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = ca_pem {
        let added = rustls::pki_types::CertificateDer::pem_slice_iter(pem.as_bytes())
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| format!("invalid ca_pem: {e}"))?;
        if added.is_empty() {
            return Err("ca_pem contains no certificates".to_string());
        }
        for cert in added {
            roots.add(cert).map_err(|e| format!("invalid ca_pem certificate: {e}"))?;
        }
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS config failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// 按行读取但限制单行字节数（防止恶意/故障 server 用超长行打爆内存）。
fn read_line_capped(reader: &mut dyn BufRead, cap: usize) -> std::io::Result<String> {
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let take = pos + 1;
            if out.len() + take > cap {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line exceeds cap"));
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            break;
        }
        let take = buf.len();
        if out.len() + take > cap {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line exceeds cap"));
        }
        out.extend_from_slice(buf);
        reader.consume(take);
    }
    String::from_utf8(out)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-UTF-8 line"))
}

fn read_head(reader: &mut BufReader<Box<dyn ReadWrite>>) -> Result<HttpResponseHead> {
    let mut status = None;
    let mut headers = BTreeMap::new();
    let mut total = 0usize;
    loop {
        let line = read_line_capped(reader, MAX_HEADER_BYTES.saturating_sub(total))
            .map_err(|e| AgentError::Pipeline(format!("MCP HTTP read failed: {e}")))?;
        let n = line.len();
        if n == 0 {
            return Err(AgentError::Pipeline("MCP HTTP connection closed before response".to_string()));
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return Err(AgentError::Pipeline("MCP HTTP response headers too large".to_string()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if status.is_none() {
            let code = trimmed
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or_else(|| AgentError::Pipeline(format!("MCP HTTP invalid status line: {trimmed}")))?;
            status = Some(code);
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            return Err(AgentError::Pipeline(format!("MCP HTTP invalid header: {trimmed}")));
        };
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    Ok(HttpResponseHead {
        status: status.ok_or_else(|| AgentError::Pipeline("MCP HTTP missing status line".to_string()))?,
        headers,
    })
}

fn read_body_content(reader: &mut dyn BufRead, headers: &BTreeMap<String, String>, chunked: bool) -> Result<Vec<u8>> {
    let len = if chunked {
        0
    } else {
        headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
    };
    if len > MAX_BODY_BYTES {
        return Err(AgentError::Pipeline(format!("MCP HTTP response body too large ({len} bytes)")));
    }
    let mut body = Vec::with_capacity(len.min(64 * 1024));
    if len > 0 {
        reader
            .take(len as u64)
            .read_to_end(&mut body)
            .map_err(|e| AgentError::Pipeline(format!("MCP HTTP read body failed: {e}")))?;
    } else {
        // 无 Content-Length 或 chunked（wrapper 已解 chunk）：读到 EOF
        reader
            .take(MAX_BODY_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|e| AgentError::Pipeline(format!("MCP HTTP read body failed: {e}")))?;
        if body.len() > MAX_BODY_BYTES {
            return Err(AgentError::Pipeline("MCP HTTP response body too large".to_string()));
        }
    }
    Ok(body)
}

/// 把 HTTP/1.1 chunked 流解成普通字节流。
struct Dechunked<R: BufRead> {
    inner: R,
    remaining: usize,
    done: bool,
}

impl<R: BufRead> Dechunked<R> {
    fn new(inner: R) -> Self {
        Dechunked { inner, remaining: 0, done: false }
    }
}

impl<R: BufRead> Read for Dechunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let line = read_line_capped(&mut self.inner, 1024)?;
            let size_str = line.trim_end_matches(['\r', '\n']).split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_str, 16)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("invalid chunk size '{size_str}'")))?;
            if size == 0 {
                // 吃掉 trailer headers（直到空行）
                loop {
                    let t = read_line_capped(&mut self.inner, 1024)?;
                    if t.is_empty() || t.trim().is_empty() {
                        break;
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let want = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "chunked body truncated"));
        }
        self.remaining -= n;
        if self.remaining == 0 {
            let mut crlf = [0u8; 2];
            self.inner.read_exact(&mut crlf)?;
        }
        Ok(n)
    }
}

fn read_sse_response(reader: &mut dyn BufRead, id: u64) -> Result<Value> {
    let mut data = String::new();
    for _ in 0..MAX_SSE_EVENTS {
        let line = read_line_capped(reader, MAX_BODY_BYTES)
            .map_err(|e| AgentError::Pipeline(format!("MCP SSE read failed: {e}")))?;
        if line.is_empty() {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if !data.is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(&data) {
                    if response_id(&v) == Some(id) {
                        return Ok(response_value(v));
                    }
                }
                data.clear();
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("data:") {
            let add = rest.trim_start();
            if data.len() + add.len() + 1 > MAX_BODY_BYTES {
                return Err(AgentError::Pipeline("MCP SSE event too large".to_string()));
            }
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(add);
        }
        // event:/id:/retry: 与注释行忽略
    }
    Err(AgentError::Pipeline(format!("MCP SSE stream closed without response id {id}")))
}

fn pick_response(v: Value, want_id: Option<u64>) -> Value {
    let target = match (&v, want_id) {
        (Value::Array(items), Some(id)) => match items.iter().find(|x| response_id(x) == Some(id)) {
            Some(found) => found.clone(),
            None => return json!({ "__mcp_error": format!("MCP HTTP response missing id {id}") }),
        },
        (Value::Array(_), None) => return Value::Null,
        (_, Some(id)) if response_id(&v) != Some(id) => {
            return json!({ "__mcp_error": format!("MCP HTTP response id mismatch (expected {id})") })
        }
        (_, _) => v.clone(),
    };
    response_value(target)
}

fn response_value(v: Value) -> Value {
    if let Some(err) = v.get("error") {
        return json!({ "__mcp_error": format!(
            "MCP error: {}: {}",
            err.get("code").and_then(Value::as_i64).unwrap_or(-1),
            err.get("message").and_then(Value::as_str).unwrap_or("unknown")
        )});
    }
    v.get("result").cloned().unwrap_or(Value::Null)
}

fn response_id(v: &Value) -> Option<u64> {
    v.get("id").and_then(|id| id.as_u64())
}

fn body_preview(v: &Value) -> String {
    let s = v.to_string();
    s.chars().take(512).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parses_http_endpoints_and_rejects_credentials() {
        let e = HttpEndpoint::parse("https://example.com/mcp?x=1").unwrap();
        assert!(e.tls);
        assert_eq!((e.host.as_str(), e.port, e.path.as_str()), ("example.com", 443, "/mcp?x=1"));
        let local = HttpEndpoint::parse("http://127.0.0.1:3000").unwrap();
        assert!(local.is_loopback());
        assert_eq!(local.path, "/");
        let deceptive = HttpEndpoint::parse("http://127.0.0.1.evil.com/mcp").unwrap();
        assert!(!deceptive.is_loopback(), "字符串前缀不能当 loopback");
        assert!(HttpEndpoint::parse("http://user:pass@example.com/mcp").is_err());
        assert!(HttpEndpoint::parse("http://example.com/a b").is_err());
        assert!(HttpEndpoint::parse("ftp://example.com").is_err());
    }

    #[test]
    fn posts_json_and_reads_json_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    let len = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                    if buf.len() >= pos + 4 + len { break; }
                }
            }
            let text = String::from_utf8_lossy(&buf).to_string();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 45\r\nMcp-Session-Id: sess-1\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}").unwrap();
            text
        });
        let conn = HttpConn::new(
            &format!("http://127.0.0.1:{port}/mcp"),
            &BTreeMap::new(),
            None,
            None,
            Duration::from_secs(3),
        ).unwrap();
        let out = conn.send_with_timeout("initialize", json!({"protocolVersion":"2025-03-26"}), Duration::from_secs(3)).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(conn.session.lock().unwrap().as_deref(), Some("sess-1"));
        let req = server.join().unwrap();
        assert!(req.starts_with("POST /mcp HTTP/1.1"), "{req}");
        assert!(req.contains("Accept: application/json, text/event-stream"), "{req}");
    }

    #[test]
    fn json_rpc_error_surfaces_as_transport_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    let len = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                    if buf.len() >= pos + 4 + len { break; }
                }
            }
            let body = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32601,\"message\":\"nope\"}}";
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
            s.write_all(resp.as_bytes()).unwrap();
            s.write_all(body).unwrap();
        });
        let conn = HttpConn::new(&format!("http://127.0.0.1:{port}/mcp"), &BTreeMap::new(), None, None, Duration::from_secs(3)).unwrap();
        let err = conn.send_with_timeout("tools/list", json!({}), Duration::from_secs(3)).unwrap_err().to_string();
        assert!(err.contains("nope") && err.contains("-32601"), "{err}");
        server.join().unwrap();
    }

    #[cfg(feature = "test-tls")]
    #[test]
    fn https_with_custom_ca_handshakes_and_exports() {
        use rustls::pki_types::PrivateKeyDer;

        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cfg = rustls::ServerConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::Pkcs8(key_pair.serialize_der().into()),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(Arc::new(cfg)).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            let mut buf = [0u8; 4096];
            let _ = tls.read(&mut buf).unwrap();
            let body = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tls\":true}}";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            tls.write_all(resp.as_bytes()).unwrap();
            tls.write_all(body).unwrap();
        });
        let conn = HttpConn::new(
            &format!("https://localhost:{port}/mcp"),
            &BTreeMap::new(),
            None,
            Some(cert.pem()),
            Duration::from_secs(5),
        ).unwrap();
        let out = conn.send_with_timeout("initialize", json!({}), Duration::from_secs(5)).unwrap();
        assert_eq!(out["tls"], true);
        server.join().unwrap();
    }

    #[test]
    fn notification_accepts_200_with_empty_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    let len = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                    if buf.len() >= pos + 4 + len { break; }
                }
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let conn = HttpConn::new(&format!("http://127.0.0.1:{port}/mcp"), &BTreeMap::new(), None, None, Duration::from_secs(3)).unwrap();
        conn.notify("notifications/initialized", json!({})).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn bearer_token_crlf_is_rejected() {
        let name = format!("AK_MCP_TOKEN_{}", std::process::id());
        std::env::set_var(&name, "token\r\nX-Injected: 1");
        let err = match HttpConn::new(
            "https://example.com/mcp",
            &BTreeMap::new(),
            Some(&name),
            None,
            Duration::from_secs(1),
        ) {
            Ok(_) => panic!("CRLF token must be rejected"),
            Err(e) => e.to_string(),
        };
        std::env::remove_var(&name);
        assert!(err.contains("CR/LF"), "{err}");
    }

    #[test]
    fn mismatched_json_response_id_is_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                    let len = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                    if buf.len() >= pos + 4 + len { break; }
                }
            }
            let body = b"{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{}}";
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len());
            s.write_all(resp.as_bytes()).unwrap();
            s.write_all(body).unwrap();
        });
        let conn = HttpConn::new(&format!("http://127.0.0.1:{port}/mcp"), &BTreeMap::new(), None, None, Duration::from_secs(3)).unwrap();
        let err = conn.send_with_timeout("tools/list", json!({}), Duration::from_secs(3)).unwrap_err().to_string();
        assert!(err.contains("id mismatch"), "{err}");
    }

    #[test]
    fn reads_chunked_and_sse_responses() {
        // chunked JSON
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        let len = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                        if buf.len() >= pos + 4 + len { break; }
                    }
                }
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n29\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"a\":1}}\r\n0\r\n\r\n").unwrap();
            });
            let conn = HttpConn::new(&format!("http://127.0.0.1:{port}/mcp"), &BTreeMap::new(), None, None, Duration::from_secs(3)).unwrap();
            let out = conn.send_with_timeout("tools/list", json!({}), Duration::from_secs(3)).unwrap();
            assert_eq!(out["a"], 1);
            server.join().unwrap();
        }
        // SSE response with a notification first
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let _server = std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        let len = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                        if buf.len() >= pos + 4 + len { break; }
                    }
                }
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
                s.write_all(b"2a\r\nevent: message\ndata: {\"method\":\"notify\"}\n\n\r\n").unwrap();
                s.write_all(b"30\r\nevent: message\ndata: {\"id\":1,\"result\":{\"x\":2}}\n\n\r\n").unwrap();
                s.write_all(b"0\r\n\r\n").unwrap();
            });
            let conn = HttpConn::new(&format!("http://127.0.0.1:{port}/mcp"), &BTreeMap::new(), None, None, Duration::from_secs(3)).unwrap();
            let out = conn.send_with_timeout("tools/call", json!({}), Duration::from_secs(3)).unwrap();
            assert_eq!(out["x"], 2);
        }
    }
}
