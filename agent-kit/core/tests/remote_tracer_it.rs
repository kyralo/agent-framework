//! 远端 tracer 异步队列：慢插件不得阻塞调用方；队列满丢最新并有计数。

use std::net::TcpStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use agent_kit::contracts::{CallCtx, Tracer};
use agent_kit::engine::remote::RemoteTracer;
use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use serde_json::json;

const MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "layers": { "policy": {
    "tracer": { "extensions": [ { "plugin": "slow", "mode": "replace", "required": true } ] }
  } }
}"#;

#[test]
fn slow_tracer_plugin_does_not_block_spans() {
    let manifest = Arc::new(Manifest::parse(MANIFEST).unwrap());
    let server = PipelineServer::start(manifest, "127.0.0.1:0").unwrap();
    let mut plugin = TcpStream::connect(server.local_addr()).unwrap();
    plugin.set_nodelay(true).unwrap();
    let hello = Envelope {
        kind: Kind::Hello,
        ..Envelope::request("h1", "", "", "", json!({
            "protocol": 1, "plugin": "slow",
            "implements": [ { "slot": "tracer", "mode": "replace" } ]
        }))
    };
    write_frame(&mut plugin, &hello).unwrap();
    let ack = read_frame(&mut plugin).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 1, "{:?}", ack.payload);

    // 插件侧每次 span 睡 10ms——若 tracer 同步调用，5000 次会超过 50s。
    thread::spawn(move || {
        while let Ok(Some(req)) = read_frame(&mut plugin) {
            if req.kind != Kind::Request {
                continue;
            }
            thread::sleep(Duration::from_millis(10));
            let _ = write_frame(&mut plugin, &Envelope::response(&req.id, json!({ "ok": true })));
        }
    });
    let missing = server.wait_for(&["slow".to_string()], Duration::from_secs(2));
    assert!(missing.is_empty(), "plugin did not register: {missing:?}");

    let conn = server.plugin("slow").expect("plugin conn");
    let tracer = RemoteTracer::with_queue_size(conn, 64);
    let ctx = CallCtx {
        session_id: "s".into(),
        run_id: "r".into(),
        call_id: "c".into(),
        trace_id: "t".into(),
        roles: vec![],
    };

    let started = Instant::now();
    for i in 0..5000 {
        tracer.span(&ctx, "tool", &format!("span-{i}"));
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "tracer.span must be non-blocking, took {elapsed:?}"
    );
    assert!(tracer.dropped() > 0, "a 64-slot queue must drop spans under a slow plugin");
}
