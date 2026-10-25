use std::time::{SystemTime, UNIX_EPOCH};

use crate::contracts::{CallCtx, Tracer};

fn epoch_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

/// 写 stderr，带 Unix 毫秒时间戳，便于与其他日志按时间对齐。
pub struct StderrTracer;

impl Tracer for StderrTracer {
    fn span(&self, ctx: &CallCtx, name: &str, detail: &str) {
        eprintln!("[trace {} {} run {}] {name}: {detail}", epoch_ms(), ctx.trace_id, ctx.run_id);
    }
}
