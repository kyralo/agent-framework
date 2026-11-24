//! MCP 端到端：清单 `tools.builtin = "mcp"` → 启动 stdio server → 发现/注册工具 →
//! 副作用分级生效。用一个 Python 假 MCP server，不需要网络。

use std::sync::Arc;

use agent_kit::contracts::{CallCtx, SideEffect};
use agent_kit::defaults::CliFrontend;
use agent_kit::manifest::Manifest;
use agent_kit::runtime::Runtime;
use serde_json::json;

const SERVER: &str = r#"
import json, sys

def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        reply({"jsonrpc":"2.0","id":req["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        reply({"jsonrpc":"2.0","id":req["id"],"result":{"tools":[
            {"name":"search","description":"search","inputSchema":{"type":"object"}},
            {"name":"delete","description":"delete","inputSchema":{"type":"object"}}
        ]}})
    elif method == "tools/call":
        name = req["params"]["name"]
        reply({"jsonrpc":"2.0","id":req["id"],"result":{"content":[{"type":"text","text":"called:"+name}],"isError":False}})
    elif method == "shutdown":
        break
"#;

fn can_run_python() -> bool {
    std::process::Command::new("python3").arg("--version").output().is_ok()
}

#[test]
fn mcp_builtin_registers_tools_with_configured_side_effects() {
    if !can_run_python() {
        eprintln!("skip: python3 not available");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "agent-kit-mcp-it-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("server.py");
    std::fs::write(&script, SERVER).unwrap();

    let manifest_json = json!({
        "manifest_version": 1,
        "protocol_version": 1,
        "layers": { "capability": { "tools": {
            "builtin": "mcp",
            "config": {
                "command": "python3",
                "args": [script.to_string_lossy()],
                "default_side_effect": "write",
                "side_effects": { "search": "read" }
            }
        } } }
    });
    let manifest = Manifest::parse(&manifest_json.to_string()).unwrap();
    manifest.validate().unwrap();
    let rt = Runtime::build(&manifest, None, Arc::new(CliFrontend)).unwrap();

    let search = rt.tools.get("search").expect("search tool registered");
    assert_eq!(search.spec().side_effect, SideEffect::Read, "side_effects 覆盖应生效");
    let delete = rt.tools.get("delete").expect("delete tool registered");
    assert_eq!(delete.spec().side_effect, SideEffect::Write, "未列出的工具用 default_side_effect");

    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let out = search.invoke(&ctx, &json!({})).unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("called:search"), "{}", out.content);

    std::fs::remove_dir_all(&dir).ok();
}

const SERVER_CONCURRENT: &str = r#"
import json, sys, threading, time

lock = threading.Lock()
def reply(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def handle(req):
    method = req.get("method")
    if method == "initialize":
        reply({"jsonrpc":"2.0","id":req["id"],"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"fake","version":"0"}}})
    elif method == "tools/list":
        reply({"jsonrpc":"2.0","id":req["id"],"result":{"tools":[
            {"name":"slow_a","description":"a","inputSchema":{"type":"object"}},
            {"name":"slow_b","description":"b","inputSchema":{"type":"object"}}
        ]}})
    elif method == "tools/call":
        time.sleep(0.25)
        reply({"jsonrpc":"2.0","id":req["id"],"result":{"content":[{"type":"text","text":"done:"+req["params"]["name"]}],"isError":False}})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    if req.get("method") == "notifications/initialized":
        continue
    threading.Thread(target=handle, args=(req,), daemon=True).start()
"#;

#[test]
fn concurrent_tool_calls_are_multiplexed() {
    if !can_run_python() {
        eprintln!("skip: python3 not available");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "agent-kit-mcp-conc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("server.py");
    std::fs::write(&script, SERVER_CONCURRENT).unwrap();

    let manifest_json = json!({
        "manifest_version": 1,
        "protocol_version": 1,
        "layers": { "capability": { "tools": {
            "builtin": "mcp",
            "config": { "command": "python3", "args": [script.to_string_lossy()] }
        } } }
    });
    let manifest = Manifest::parse(&manifest_json.to_string()).unwrap();
    let rt = Runtime::build(&manifest, None, Arc::new(CliFrontend)).unwrap();
    let a = rt.tools.get("slow_a").unwrap();
    let b = rt.tools.get("slow_b").unwrap();
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };

    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        let ctx_a = ctx.clone();
        let ctx_b = ctx.clone();
        let ha = scope.spawn(move || a.invoke(&ctx_a, &json!({})).unwrap());
        let hb = scope.spawn(move || b.invoke(&ctx_b, &json!({})).unwrap());
        let ra = ha.join().unwrap();
        let rb = hb.join().unwrap();
        assert!(ra.content.contains("done:slow_a"), "{}", ra.content);
        assert!(rb.content.contains("done:slow_b"), "{}", rb.content);
    });
    let elapsed = started.elapsed();
    assert!(elapsed < std::time::Duration::from_millis(450),
        "两个 250ms 的 MCP 调用应并发(总耗时 < 450ms), 实际 {elapsed:?}");

    std::fs::remove_dir_all(&dir).ok();
}

/// 最小 HTTP/1.1 假 MCP server：每个请求一条连接（与客户端一致）。
fn serve_http_mcp(listener: std::net::TcpListener, requests: Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    for _ in 0..4 {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let (head, body) = loop {
            let n = s.read(&mut chunk).unwrap();
            assert!(n > 0, "client closed before request");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + len {
                    break (head, String::from_utf8_lossy(&buf[pos + 4..pos + 4 + len]).to_string());
                }
            }
        };
        requests.lock().unwrap().push(format!("{head}\n{body}"));
        let req: serde_json::Value = serde_json::from_str(&body).unwrap();
        let method = req["method"].as_str().unwrap_or("");
        if method == "notifications/initialized" {
            s.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            continue;
        }
        let id = req["id"].as_u64().unwrap();
        let (result, session) = match method {
            "initialize" => (
                json!({"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"http-fake","version":"0"}}),
                "Mcp-Session-Id: sess-http-1\r\n",
            ),
            "tools/list" => (
                json!({"tools":[{"name":"http_search","description":"search","inputSchema":{"type":"object"}}]}),
                "",
            ),
            "tools/call" => (
                json!({"content":[{"type":"text","text":format!("http-called:{}", req["params"]["name"].as_str().unwrap_or(""))}],"isError":false}),
                "",
            ),
            other => panic!("unexpected method {other}"),
        };
        let body = json!({"jsonrpc":"2.0","id":id,"result":result}).to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{session}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(resp.as_bytes()).unwrap();
    }
}

#[test]
fn mcp_http_builtin_discovers_and_calls_tools_with_session() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server = {
        let requests = requests.clone();
        std::thread::spawn(move || serve_http_mcp(listener, requests))
    };

    let manifest_json = json!({
        "manifest_version": 1,
        "protocol_version": 1,
        "layers": { "capability": { "tools": {
            "builtin": "mcp",
            "config": { "url": format!("http://127.0.0.1:{port}/mcp") }
        } } }
    });
    let manifest = Manifest::parse(&manifest_json.to_string()).unwrap();
    manifest.validate().unwrap();
    let rt = Runtime::build(&manifest, None, Arc::new(CliFrontend)).unwrap();

    let tool = rt.tools.get("http_search").expect("HTTP MCP tool registered");
    let ctx = CallCtx { session_id: "s".into(), run_id: "r".into(), call_id: "c".into(), trace_id: "t".into(), roles: vec![] };
    let out = tool.invoke(&ctx, &json!({})).unwrap();
    assert!(out.content.contains("http-called:http_search"), "{}", out.content);
    drop(rt);
    server.join().unwrap();

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4, "initialize / initialized / tools.list / tools.call");
    assert!(requests[0].contains("\"protocolVersion\":\"2025-03-26\""), "{}", requests[0]);
    let list = requests.iter().find(|r| r.contains("tools/list")).expect("tools/list 请求");
    assert!(list.contains("Mcp-Session-Id: sess-http-1"), "会话 id 必须回传: {list}");
    assert!(list.contains("MCP-Protocol-Version: 2025-03-26"), "协商版本必须回传: {list}");
}
