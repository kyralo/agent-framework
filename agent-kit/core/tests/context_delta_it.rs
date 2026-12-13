//! 远端 context 槽位的增量历史：首步定义性全量，后续只发后缀；
//! 插件侧按 history_base 缓存重建全量后交给业务组装器。

use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use agent_kit::contracts::context::Assembled;
use agent_kit::contracts::{CallCtx, ContextAssembler, Message};
use agent_kit::engine::remote::RemoteContextAssembler;
use agent_kit::manifest::Manifest;
use agent_kit::pipeline::codec::{read_frame, write_frame};
use agent_kit::pipeline::{Envelope, Kind, PipelineServer};
use serde_json::json;

const MANIFEST: &str = r#"{
  "manifest_version": 1, "protocol_version": 1,
  "layers": { "capability": {
    "context": { "extensions": [ { "plugin": "ctx", "mode": "replace", "required": true } ] }
  } }
}"#;

struct Passthrough;
impl ContextAssembler for Passthrough {
    fn assemble(
        &self,
        _system: Option<&str>,
        history: &[Message],
        _notes: &[String],
        _budget: usize,
    ) -> agent_kit::error::Result<Assembled> {
        Ok(Assembled::passthrough(history.to_vec()))
    }
}

#[test]
fn context_assemble_sends_only_the_appended_suffix() {
    let manifest = Arc::new(Manifest::parse(MANIFEST).unwrap());
    let server = PipelineServer::start(manifest, "127.0.0.1:0").unwrap();
    let mut plugin = TcpStream::connect(server.local_addr()).unwrap();
    plugin.set_nodelay(true).unwrap();
    let hello = Envelope {
        kind: Kind::Hello,
        ..Envelope::request("h1", "", "", "", json!({
            "protocol": 1, "plugin": "ctx",
            "capabilities": { "incremental_history": true },
            "implements": [ { "slot": "context", "mode": "replace" } ]
        }))
    };
    write_frame(&mut plugin, &hello).unwrap();
    let ack = read_frame(&mut plugin).unwrap().unwrap();
    assert_eq!(ack.kind, Kind::HelloAck);
    assert_eq!(ack.payload["accepted"].as_array().unwrap().len(), 1, "{:?}", ack.payload);

    // (defining, sent_messages, reconstructed_full)
    let shapes: Arc<Mutex<Vec<(bool, usize, usize)>>> = Arc::new(Mutex::new(vec![]));
    let shapes_plugin = shapes.clone();
    thread::spawn(move || {
        let mut cache: HashMap<String, Vec<Message>> = HashMap::new();
        while let Ok(Some(req)) = read_frame(&mut plugin) {
            if req.kind != Kind::Request || req.slot != "context" || req.method != "assemble" {
                continue;
            }
            let base = &req.payload["history_base"];
            let sent: Vec<Message> =
                serde_json::from_value(req.payload["messages"].clone()).unwrap_or_default();
            let id = base["id"].as_str().unwrap_or("").to_string();
            let count = base["count"].as_u64().unwrap_or(0) as usize;
            let defining = base["defining"].as_bool().unwrap_or(false);
            let full = if defining {
                sent.clone()
            } else {
                let mut full = cache.get(&id).cloned().unwrap_or_default();
                assert_eq!(full.len(), count, "plugin cache base count mismatch");
                full.extend(sent.iter().cloned());
                full
            };
            shapes_plugin.lock().unwrap().push((defining, sent.len(), full.len()));
            cache.insert(id, full.clone());
            let _ = write_frame(&mut plugin, &Envelope::response(&req.id, json!({ "messages": full })));
        }
    });
    let missing = server.wait_for(&["ctx".to_string()], Duration::from_secs(2));
    assert!(missing.is_empty(), "plugin did not register: {missing:?}");

    let asm = RemoteContextAssembler::with_fallback(
        server.plugin("ctx").unwrap(),
        true,
        Arc::new(Passthrough),
    );
    let ctx = CallCtx {
        session_id: "s".into(),
        run_id: "r-context-delta".into(),
        call_id: String::new(),
        trace_id: "t".into(),
        roles: vec![],
    };
    let mut history = vec![Message::system("sys"), Message::user("go")];
    for i in 0..10 {
        let out = asm.assemble_with_ctx(&ctx, Some("sys"), &history, &[], 10_000).unwrap();
        assert_eq!(out.messages.len(), history.len(), "passthrough must preserve history");
        history.push(Message::assistant(format!("a{i}")));
    }

    let shapes = shapes.lock().unwrap();
    assert_eq!(shapes.len(), 10);
    assert!(shapes[0].0, "first request must be a defining full snapshot");
    assert_eq!(shapes[0].1, 2, "first request sends the full 2-message base");
    for (i, (defining, sent, full)) in shapes.iter().enumerate().skip(1) {
        assert!(!defining, "step {i} must be incremental");
        assert_eq!(*sent, 1, "step {i} sends only the appended message");
        assert_eq!(*full, i + 2, "plugin reconstructs the full history");
    }
}
