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
