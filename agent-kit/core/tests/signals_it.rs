//! SIGTERM / SIGINT 优雅关停回归：信号监视线程必须触发 draining 并让基座正常退出。
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MANIFEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../manifest.minimal.json");

fn assert_graceful_exit(sig: i32) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-kit"))
        .args(["serve", "--manifest", MANIFEST])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn agent-kit serve");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read ready line");
    assert!(line.starts_with("AGENT_KIT_READY "), "unexpected ready line: {line:?}");

    unsafe {
        libc::kill(child.id() as libc::pid_t, sig);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            assert!(status.success(), "serve exited non-zero after signal {sig}: {status}");
            return;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("serve did not exit within 5s after signal {sig}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sigterm_and_sigint_gracefully_drain_and_exit() {
    assert_graceful_exit(libc::SIGTERM);
    assert_graceful_exit(libc::SIGINT);
}
