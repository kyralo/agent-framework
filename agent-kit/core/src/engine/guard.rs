//! guard：把"规则必须生效"这件事做在引擎里。规则的内容来自清单（profile、limits）或扩展（权限策略）。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::contracts::{CallCtx, Decision, PermissionPolicy, RunState, ToolSpec};
use crate::engine::registry::manifest::Profile;

/// 整棵运行树共享的预算：总步数与总时限。同步子运行克隆它扣同一份；异步子经 fork_detached 独立扣减。
/// 取消标记是**组合**的（Vec）：异步 delegate 在父预算上叠加自己的 handle 标记，
/// 克隆沿树携带全部祖先标记——嵌套异步委派（root → d-1 → d-2）时 cancel d-1，
/// d-2 的预算里同样有 d-1 的标记，整棵子树到点即停。
/// （历史缺陷：替换语义 `cancel = Some(new)` 丢掉祖先标记，嵌套时取消只停一层。）
#[derive(Clone, Debug)]
pub struct Budget {
    remaining_steps: Arc<AtomicU32>,
    /// 整棵运行树共享的 token 预算；u64::MAX 表示不限。
    remaining_tokens: Arc<AtomicU64>,
    /// 整棵运行树共享的成本预算（微美元）；u64::MAX 表示不限。
    remaining_cost_micros: Arc<AtomicU64>,
    deadline: Option<Instant>,
    /// 组合取消标记：Arc<Mutex> 使 &self 可叠加，且 clone 共享同一集合（与 remaining_steps 同语义）。
    cancels: std::sync::Arc<std::sync::Mutex<Vec<Arc<AtomicBool>>>>,
}

impl Budget {
    /// `timeout_ms == 0` 表示不限时；token/成本不限。
    pub fn new(total_steps: u32, timeout_ms: u64) -> Self {
        Self::with_limits(total_steps, timeout_ms, u64::MAX, u64::MAX)
    }

    /// 完整预算：步数 + 时限 + token + 成本（微美元）。`u64::MAX` 表示该维度不限。
    pub fn with_limits(total_steps: u32, timeout_ms: u64, total_tokens: u64, total_cost_micros: u64) -> Self {
        Budget {
            remaining_steps: Arc::new(AtomicU32::new(total_steps)),
            remaining_tokens: Arc::new(AtomicU64::new(total_tokens)),
            remaining_cost_micros: Arc::new(AtomicU64::new(total_cost_micros)),
            deadline: (timeout_ms > 0).then(|| Instant::now() + Duration::from_millis(timeout_ms)),
            cancels: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// 给这棵子树**叠加**一个取消标记：guard 在步骤边界检查，任一标记置位即停
    /// （协作式——已开始的工具调用不中断）。
    pub fn with_cancel(self, cancel: Arc<AtomicBool>) -> Self {
        self.cancels.lock().expect("budget poisoned").push(cancel);
        self
    }

    /// &self 变体：向已有预算叠加取消标记（异步 fork 后叠加 own flag）。
    pub fn add_cancel(&self, cancel: Arc<AtomicBool>) {
        self.cancels.lock().expect("budget poisoned").push(cancel);
    }

    /// 异步子运行的独立预算：从父预算**授予** steps 步（快照父的时限与取消标记）。
    /// 与同步子运行的"共享同一原子"不同——异步子在线程里独立扣减，父可经
    /// `budget_grant` 再协商追加（从父预算剩余转入，总上限不被突破）。
    /// 取消标记复制自父：祖先 handle 取消沿树传播的语义不变。
    pub fn fork_detached(&self, steps: u32) -> Budget {
        let deadline = self.deadline;
        Budget {
            remaining_steps: Arc::new(AtomicU32::new(steps)),
            // token/成本是整棵运行树共享的硬顶——异步子运行也扣同一份。
            remaining_tokens: self.remaining_tokens.clone(),
            remaining_cost_micros: self.remaining_cost_micros.clone(),
            deadline,
            cancels: std::sync::Arc::new(std::sync::Mutex::new(self.cancels.lock().expect("budget poisoned").clone())),
        }
    }

    /// 再协商：向该预算追加 n 步（调用方先从自己的预算扣减）。
    pub fn grant(&self, n: u32) {
        self.remaining_steps.fetch_add(n, Ordering::SeqCst);
    }

    /// 一次扣减 n 步（budget_grant 的父侧扣减）。
    pub fn spend_step_n(&self, n: u32) {
        let _ = self
            .remaining_steps
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                Some(cur.saturating_sub(n))
            });
    }

    pub fn spend_step(&self) {
        let _ = self
            .remaining_steps
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                Some(n.saturating_sub(1))
            });
    }

    pub fn remaining_steps(&self) -> u32 {
        self.remaining_steps.load(Ordering::SeqCst)
    }

    /// 扣减一次 LLM 调用的 token 与成本（微美元）。运行树共享，原子饱和。
    pub fn spend_usage(&self, tokens: u64, cost_micros: u64) {
        let _ = self.remaining_tokens.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            Some(n.saturating_sub(tokens))
        });
        let _ = self.remaining_cost_micros.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            Some(n.saturating_sub(cost_micros))
        });
    }

    pub fn remaining_tokens(&self) -> u64 {
        self.remaining_tokens.load(Ordering::SeqCst)
    }

    pub fn remaining_cost_micros(&self) -> u64 {
        self.remaining_cost_micros.load(Ordering::SeqCst)
    }

    /// 任一本运行树上的取消标记已置位（控制面 cancel / 祖先取消）。
    pub fn cancelled(&self) -> bool {
        self.cancels
            .lock()
            .expect("budget poisoned")
            .iter()
            .any(|f| f.load(Ordering::SeqCst))
    }

    fn exhausted(&self) -> Option<String> {
        if self.cancelled() {
            return Some("run cancelled by parent".to_string());
        }
        if self.remaining_steps() == 0 {
            return Some("run tree step budget exhausted".to_string());
        }
        if self.remaining_tokens() == 0 {
            return Some("run tree token budget exhausted".to_string());
        }
        if self.remaining_cost_micros() == 0 {
            return Some("run tree cost budget exhausted".to_string());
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
    match budget.exhausted() {
        // 根运行的 agent.cancel 不是"父运行取消"；子运行保留固定文案，
        // 异步委派的 finish 分类依赖该子串。
        Some(reason) if reason == "run cancelled by parent" && state.parent_run_id.is_none() => {
            Some("run cancelled".to_string())
        }
        other => other,
    }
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
    fn token_and_cost_budgets_are_shared_and_exhausted() {
        let b = Budget::with_limits(2, 0, 100, 1_000_000);
        let child = b.clone();
        child.spend_usage(60, 600_000);
        b.spend_usage(40, 400_000);
        assert_eq!(b.remaining_tokens(), 0);
        assert_eq!(b.remaining_cost_micros(), 0);
        let reason = b.exhausted().expect("budget should be exhausted");
        assert!(reason.contains("token") || reason.contains("cost"), "{reason}");
    }

    #[test]
    fn detached_async_budget_shares_token_and_cost_caps() {
        let parent = Budget::with_limits(4, 0, 50, 500_000);
        let child = parent.fork_detached(2);
        child.spend_usage(30, 200_000);
        assert_eq!(parent.remaining_tokens(), 20);
        assert_eq!(parent.remaining_cost_micros(), 300_000);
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
