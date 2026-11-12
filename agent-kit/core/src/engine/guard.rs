//! guard：把"规则必须生效"这件事做在引擎里。规则的内容来自清单（profile、limits）或扩展（权限策略）。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::contracts::{CallCtx, Decision, PermissionPolicy, RunState, ToolSpec};
use crate::engine::registry::manifest::Profile;

/// 整棵运行树共享的预算：总步数与总时限。子运行克隆它，扣的是同一份。
/// 取消标记是**组合**的（Vec）：异步 delegate 在父预算上叠加自己的 handle 标记，
/// 克隆沿树携带全部祖先标记——嵌套异步委派（root → d-1 → d-2）时 cancel d-1，
/// d-2 的预算里同样有 d-1 的标记，整棵子树到点即停。
/// （历史缺陷：替换语义 `cancel = Some(new)` 丢掉祖先标记，嵌套时取消只停一层。）
#[derive(Clone)]
pub struct Budget {
    remaining_steps: Arc<AtomicU32>,
    deadline: Option<Instant>,
    cancels: Vec<Arc<AtomicBool>>,
}

impl Budget {
    /// `timeout_ms == 0` 表示不限时。
    pub fn new(total_steps: u32, timeout_ms: u64) -> Self {
        Budget {
            remaining_steps: Arc::new(AtomicU32::new(total_steps)),
            deadline: (timeout_ms > 0).then(|| Instant::now() + Duration::from_millis(timeout_ms)),
            cancels: Vec::new(),
        }
    }

    /// 给这棵子树**叠加**一个取消标记：guard 在步骤边界检查，任一标记置位即停
    /// （协作式——已开始的工具调用不中断）。
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancels.push(cancel);
        self
    }

    pub fn spend_step(&self) {
        let _ = self.remaining_steps.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(1)));
    }

    pub fn remaining_steps(&self) -> u32 {
        self.remaining_steps.load(Ordering::SeqCst)
    }

    fn exhausted(&self) -> Option<String> {
        if self.cancels.iter().any(|f| f.load(Ordering::SeqCst)) {
            return Some("run cancelled by parent".to_string());
        }
        if self.remaining_steps() == 0 {
            return Some("run tree step budget exhausted".to_string());
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Some("run deadline exceeded".to_string());
        }
        None
    }
}

/// 进入下一步（调用模型）前的检查。返回 `Some(原因)` 即必须停止。
pub fn check_step(profile: &Profile, state: &RunState, budget: &Budget) -> Option<String> {
    if state.steps >= profile.max_steps {
        return Some(format!("profile '{}' reached max steps ({})", state.profile, profile.max_steps));
    }
    budget.exhausted()
}

/// profile 的工具白名单。没写 `tools` 表示全部可用。
pub fn tool_allowed(profile: &Profile, name: &str) -> bool {
    profile.tools.as_ref().is_none_or(|list| list.iter().any(|t| t == name))
}

pub enum Verdict {
    Run,
    Ask(String),
    Deny(String),
}

/// 权限执行点：每次工具调用前必经。`already_approved` 为真时，"询问"视为已获批准（恢复后）。
/// 主体角色经 `ctx.roles` 传入（RBAC）。
pub fn authorize(policy: &dyn PermissionPolicy, ctx: &CallCtx, spec: &ToolSpec, args: &Value, already_approved: bool) -> Verdict {
    match policy.check(ctx, spec, args) {
        Decision::Allow => Verdict::Run,
        Decision::Deny(r) => Verdict::Deny(r),
        Decision::Ask(_) if already_approved => Verdict::Run,
        Decision::Ask(r) => Verdict::Ask(r),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_is_shared_between_clones_and_saturates() {
        let b = Budget::new(2, 0);
        let child = b.clone();
        child.spend_step();
        b.spend_step();
        b.spend_step();
        assert_eq!(b.remaining_steps(), 0);
        assert!(child.exhausted().is_some());
    }

    #[test]
    fn allowlist_none_means_all() {
        let all = Profile::default();
        assert!(tool_allowed(&all, "anything"));
        let some = Profile { tools: Some(vec!["a".into()]), ..Profile::default() };
        assert!(tool_allowed(&some, "a"));
        assert!(!tool_allowed(&some, "b"));
    }
}
