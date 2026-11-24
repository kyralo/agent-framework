//! Guardrail 执行器：多实现并行检查，任一拒绝/故障即拒绝（fail-closed）。
//!
//! 空链零开销（直接返回，不建线程）；单实现直接调用；多实现用 scoped thread
//! 并行——一个慢检查不会串行拖累其他策略。

use std::sync::Arc;

use serde_json::Value;

use crate::contracts::{CallCtx, Guardrail, GuardrailStage, GuardrailVerdict};
use crate::error::{AgentError, Result};

pub fn check_all(
    guards: &[Arc<dyn Guardrail>],
    ctx: &CallCtx,
    stage: GuardrailStage,
    payload: &Value,
) -> Result<()> {
    if guards.is_empty() {
        return Ok(());
    }
    if guards.len() == 1 {
        return check_one(guards[0].as_ref(), ctx, stage, payload);
    }
    let outcomes: Vec<std::thread::Result<(String, Result<GuardrailVerdict>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = guards
            .iter()
            .map(|g| {
                let g = g.clone();
                scope.spawn(move || (g.name().to_string(), g.check(ctx, stage, payload)))
            })
            .collect();
        handles.into_iter().map(|h| h.join()).collect()
    });
    for outcome in outcomes {
        match outcome {
            Ok((_name, Ok(GuardrailVerdict::Allow))) => {}
            Ok((name, Ok(GuardrailVerdict::Block { reason }))) => {
                return Err(AgentError::Guardrail(format!(
                    "guardrail '{name}' blocked {}: {reason}",
                    stage.as_str()
                )))
            }
            Ok((name, Err(e))) => {
                return Err(AgentError::Guardrail(format!(
                    "guardrail '{name}' failed during {} (fail-closed): {e}",
                    stage.as_str()
                )))
            }
            Err(_) => {
                return Err(AgentError::Guardrail(format!(
                    "guardrail thread panicked during {} (fail-closed)",
                    stage.as_str()
                )))
            }
        }
    }
    Ok(())
}

fn check_one(g: &dyn Guardrail, ctx: &CallCtx, stage: GuardrailStage, payload: &Value) -> Result<()> {
    match g.check(ctx, stage, payload) {
        Ok(GuardrailVerdict::Allow) => Ok(()),
        Ok(GuardrailVerdict::Block { reason }) => Err(AgentError::Guardrail(format!(
            "guardrail '{}' blocked {}: {reason}",
            g.name(),
            stage.as_str()
        ))),
        Err(e) => Err(AgentError::Guardrail(format!(
            "guardrail '{}' failed during {} (fail-closed): {e}",
            g.name(),
            stage.as_str()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    fn ctx() -> CallCtx {
        CallCtx {
            session_id: "s".into(),
            run_id: "r".into(),
            call_id: "c".into(),
            trace_id: "t".into(),
            roles: vec![],
        }
    }

    struct Gate {
        started: std::sync::mpsc::Sender<()>,
        release: Arc<(Mutex<bool>, Condvar)>,
        verdict: GuardrailVerdict,
    }

    impl Guardrail for Gate {
        fn name(&self) -> &str { "gate" }
        fn check(&self, _ctx: &CallCtx, _stage: GuardrailStage, _payload: &Value) -> Result<GuardrailVerdict> {
            let _ = self.started.send(());
            let (lock, cv) = &*self.release;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            Ok(self.verdict.clone())
        }
    }

    #[test]
    fn multiple_guardrails_run_in_parallel() {
        let (tx, rx) = std::sync::mpsc::channel();
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let guards: Vec<Arc<dyn Guardrail>> = (0..2)
            .map(|_| Arc::new(Gate { started: tx.clone(), release: release.clone(), verdict: GuardrailVerdict::Allow }) as Arc<dyn Guardrail>)
            .collect();
        let c = ctx();
        let handle = std::thread::spawn(move || check_all(&guards, &c, GuardrailStage::Input, &json!({"input":"x"})));
        // 若串行，第二个 started 永远等不到（第一个卡在 release）——超时即证伪。
        rx.recv_timeout(Duration::from_secs(2)).expect("guardrail #1 started");
        rx.recv_timeout(Duration::from_secs(2)).expect("guardrail #2 started concurrently");
        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn block_and_error_are_both_fail_closed() {
        struct Fixed(GuardrailVerdict);
        impl Guardrail for Fixed {
            fn name(&self) -> &str { "fixed" }
            fn check(&self, _c: &CallCtx, _s: GuardrailStage, _p: &Value) -> Result<GuardrailVerdict> {
                Ok(self.0.clone())
            }
        }
        struct Broken;
        impl Guardrail for Broken {
            fn name(&self) -> &str { "broken" }
            fn check(&self, _c: &CallCtx, _s: GuardrailStage, _p: &Value) -> Result<GuardrailVerdict> {
                Err(AgentError::Tool("backend down".into()))
            }
        }
        let c = ctx();
        let blocked = vec![Arc::new(Fixed(GuardrailVerdict::Block { reason: "pii".into() })) as Arc<dyn Guardrail>];
        let err = check_all(&blocked, &c, GuardrailStage::LlmOutput, &json!({})).unwrap_err().to_string();
        assert!(err.contains("blocked llm_output") && err.contains("pii"), "{err}");

        let broken = vec![Arc::new(Broken) as Arc<dyn Guardrail>];
        let err = check_all(&broken, &c, GuardrailStage::ToolArgs, &json!({})).unwrap_err().to_string();
        assert!(err.contains("fail-closed") && err.contains("backend down"), "{err}");
    }
}
