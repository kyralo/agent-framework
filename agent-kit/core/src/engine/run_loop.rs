//! loop：内循环（ReAct）的显式状态机，加上子运行、挂起与恢复。
//!
//! 状态机只有三个位置（见 [`Cursor`]）：`AwaitModel` -> `RunTools{next}` -> 回到 `AwaitModel`，
//! 没有工具调用时进入 `Done`。**每次迁移都存一次检查点**，所以崩溃或挂起之后可以从游标继续，
//! 已经完成的工具调用不会重复执行。
//!
//! 循环本身不含策略：用哪个模型、怎么组装上下文、权限怎么判，都来自槽位。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::contracts::*;
use crate::engine::guard::{self, Budget, Verdict};
use crate::engine::registry::assemble::Runtime;
use crate::engine::state::new_id;
use crate::error::{AgentError, Result};

/// 当前 Unix 毫秒时间戳（超时预算与运行开始时间的落盘用）。
fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// 引擎内置的子运行工具名，保留给引擎。
pub const DELEGATE: &str = "delegate";

pub struct Parent {
    pub run_id: String,
    /// 子运行的深度（父深度 + 1）。
    pub depth: u32,
    pub budget: Budget,
    /// 父运行解析出的主体角色：身份沿运行树传播，子 profile 的角色与之取并集。
    pub roles: Vec<String>,
}

pub struct RunRequest {
    pub input: String,
    pub profile: Option<String>,
    /// 接入已有会话（外循环把多个根运行放在同一会话里，共享草稿区）。
    pub session_id: Option<String>,
    /// 入口声明的主体角色（RBAC），与 profile 指派的角色取并集。
    pub roles: Vec<String>,
    pub parent: Option<Parent>,
    /// 跨 run 续接会话历史：true 时启动加载 `SessionSnapshot`，成功结束写回。
    /// 默认 false 保持"每个 run 独立"的旧行为。
    pub continue_session: bool,
}

impl RunRequest {
    pub fn new(input: &str) -> Self {
        RunRequest {
            input: input.to_string(),
            profile: None,
            session_id: None,
            roles: vec![],
            parent: None,
            continue_session: false,
        }
    }
}

fn ctx_of(state: &RunState) -> CallCtx {
    CallCtx {
        session_id: state.session_id.clone(),
        run_id: state.run_id.clone(),
        call_id: String::new(),
        trace_id: state.session_id.clone(),
        roles: state.roles.clone(),
    }
}

/// 异步 delegate 注册表：handle -> 状态与结果。条目持久化落 scratch（重启后中断
/// 子运行可经 agent.resume 续跑）；进程退出时未完成的子运行被放弃（尽力而为）。
pub struct AsyncDelegateRegistry {
    entries: std::sync::Mutex<std::collections::BTreeMap<String, AsyncDelegateEntry>>,
    next: AtomicU64,
    /// 持久化句柄（装配后注入）：条目变更落 scratch（全局会话 "__delegate_registry"），
    /// 基座重启后 delegate_result / recover 仍可寻址中断的子运行。
    persistence: std::sync::Mutex<Option<std::sync::Arc<crate::engine::state::StateManager>>>,
}

/// 进程内在跑的异步 delegate 子运行数（跨 Runtime 实例共享——优雅关停据此排空）。
static ASYNC_RUNNING: AtomicU64 = AtomicU64::new(0);

/// 当前在跑的异步 delegate 子运行数：serve_base 的 draining 循环据此等待后台子运行。
pub fn running_async_delegates() -> u64 {
    ASYNC_RUNNING.load(Ordering::SeqCst)
}

#[derive(Debug, Clone)]
pub struct AsyncDelegateEntry {
    pub handle: String,
    pub profile: String,
    /// running / cancelling / cancelled / finished / failed
    pub status: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    /// 子运行的 run_id（结束后回填；运行中未知——run_id 在 start() 内生成）
    pub child_run_id: Option<String>,
    /// 取消标记：delegate_result {cancel:true} 置位，子运行在下一步骤边界到点即停
    pub cancel: Arc<AtomicBool>,
    /// 创建序（淘汰按此排序）
    pub seq: u64,
    /// 父运行的会话（持久化分组与恢复寻址）
    pub session: String,
    /// 基座重启后中断子运行转挂起时的恢复令牌（child_run_id:nonce）
    pub resume_token: Option<String>,
    /// 异步子运行的独立预算（budget_grant 再协商对象）
    pub budget: Arc<Budget>,
    /// 父运行的 run_id（预算授予的授权校验：只有父能给子追加）
    pub parent_run_id: String,
}

impl AsyncDelegateRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(AsyncDelegateRegistry {
            entries: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            next: AtomicU64::new(0),
            persistence: std::sync::Mutex::new(None),
        })
    }

    /// 注册表上限：finished/failed 的旧条目按创建序淘汰（running 不动）。
    const MAX_ENTRIES: usize = 256;

    /// 预算再协商：调用方必须是该委派的父运行；从**调用方**预算扣减、向子预算授予。
    /// 返回子预算剩余。调用方预算来自 RunRegistry（按 run_id 寻址）。
    pub fn grant_from_parent(
        &self,
        handle: &str,
        caller_run_id: &str,
        steps: u32,
        caller_budget: &Budget,
    ) -> crate::error::Result<u32> {
        let entries = self.entries.lock().expect("async delegates poisoned");
        let e = entries
            .get(handle)
            .ok_or_else(|| crate::error::AgentError::Tool(format!("unknown delegate handle '{handle}'")))?;
        if e.parent_run_id != caller_run_id {
            return Err(crate::error::AgentError::Tool(format!(
                "only the parent run '{}' may grant budget to '{handle}'",
                e.parent_run_id
            )));
        }
        if e.status != "running" {
            return Err(crate::error::AgentError::Tool(format!(
                "delegate '{handle}' is {status}; nothing to grant",
                status = e.status
            )));
        }
        if caller_budget.remaining_steps() < steps {
            return Err(crate::error::AgentError::Tool(format!(
                "caller budget has only {} step(s) left, cannot grant {steps}",
                caller_budget.remaining_steps()
            )));
        }
        caller_budget.spend_step_n(steps);
        e.budget.grant(steps);
        Ok(e.budget.remaining_steps())
    }

    /// 预算回收：父从异步子运行的**未使用**预算中取回 steps（授予的逆操作）。
    /// 与 grant 的差异：允许子运行已结束（finished/cancelled 的剩余是闲置资源）；
    /// 实际取回额 = min(请求额, 子剩余)——只回收未使用部分，防通胀语义与授予一致。
    pub fn reclaim_from_child(
        &self,
        handle: &str,
        caller_run_id: &str,
        steps: u32,
        caller_budget: &Budget,
    ) -> crate::error::Result<(u32, u32, u32)> {
        let entries = self.entries.lock().expect("async delegates poisoned");
        let e = entries
            .get(handle)
            .ok_or_else(|| crate::error::AgentError::Tool(format!("unknown delegate handle '{handle}'")))?;
        if e.parent_run_id != caller_run_id {
            return Err(crate::error::AgentError::Tool(format!(
                "only the parent run '{}' may reclaim budget from '{handle}'",
                e.parent_run_id
            )));
        }
        let take = steps.min(e.budget.remaining_steps());
        if take == 0 {
            return Err(crate::error::AgentError::Tool(format!(
                "delegate '{handle}' has no unused budget to reclaim (status {}, remaining 0)",
                e.status
            )));
        }
        e.budget.spend_step_n(take);
        caller_budget.grant(take);
        Ok((take, e.budget.remaining_steps(), caller_budget.remaining_steps()))
    }

    /// 注入持久化句柄（装配层调用）。
    pub fn set_persistence(&self, state: std::sync::Arc<crate::engine::state::StateManager>) {
        *self.persistence.lock().expect("registry poisoned") = Some(state);
    }

    /// 委派时回填预生成的 child_run_id（取消/重启路径也能寻址子运行）。
    pub fn set_child_run_id(&self, handle: &str, child_run_id: &str) {
        if let Some(e) = self.entries.lock().expect("registry poisoned").get_mut(handle) {
            e.child_run_id = Some(child_run_id.to_string());
        }
        self.persist();
    }

    /// 条目快照落盘（单一全局会话 "__delegate_registry"；变更即全量重写，量受 MAX_ENTRIES 约束）。
    fn persist(&self) {
        let snapshot = Self::snapshot_locked(&self.entries.lock().expect("registry poisoned"));
        self.persist_after(snapshot);
    }

    /// 从已加锁的条目表构建快照（调用方持有 entries 锁——persist 路径不得重入该锁）。
    fn snapshot_locked(entries: &std::collections::BTreeMap<String, AsyncDelegateEntry>) -> Vec<Value> {
        entries
            .values()
            .map(|e| {
                serde_json::json!({
                    "handle": e.handle,
                    "profile": e.profile,
                    "session": e.session,
                    "child_run_id": e.child_run_id,
                    "status": e.status,
                    "resume_token": e.resume_token,
                    "seq": e.seq,
                    "parent_run_id": e.parent_run_id,
                    "budget_remaining": e.budget.remaining_steps(),
                })
            })
            .collect()
    }

    /// 写快照（不持 entries 锁——由调用方先构建快照再释放锁）。
    fn persist_after(&self, snapshot: Vec<Value>) {
        let state = self.persistence.lock().expect("registry poisoned").clone();
        let Some(state) = state else { return };
        let _ = state.scratch_put("__delegate_registry", "__async_delegates", Value::Array(snapshot));
    }

    /// 恢复流程回写：重启后转为挂起的子运行登记回内存注册表（interrupted 视图），
    /// 使 delegate_result 能给出恢复令牌。
    pub fn note_recovered(&self, handle: &str, child_run_id: String, resume_token: String, session: String) {
        let mut entries = self.entries.lock().expect("async delegates poisoned");
        entries.insert(
            handle.to_string(),
            AsyncDelegateEntry {
                handle: handle.to_string(),
                profile: String::new(),
                status: "interrupted".into(),
                budget: Arc::new(Budget::new(0, 0)),
                parent_run_id: String::new(),
                answer: None,
                error: None,
                child_run_id: Some(child_run_id),
                cancel: Arc::new(AtomicBool::new(false)),
                seq: 0,
                session,
                resume_token: Some(resume_token),
            },
        );
    }

    /// 读取持久化快照（重启后恢复/寻址用）。
    pub fn persisted_snapshot(&self) -> Vec<Value> {
        let state = self.persistence.lock().expect("registry poisoned").clone();
        let Some(state) = state else { return vec![] };
        state
            .scratch_get("__delegate_registry", "__async_delegates")
            .ok()
            .flatten()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    /// 新建 handle 并返回与之配对的取消标记——调用方（delegate）必须把同一个
    /// Arc 挂到子运行 Budget 上，否则 cancel 永远不会被观察到（历史缺陷）。
    /// 注册一个异步委派条目并返回 (handle, 取消标记)。生命周期 API：
    /// run_loop 的委派路径与测试/恢复工具使用。
    pub fn start_handle(
        &self,
        profile: &str,
        session: &str,
        budget: Arc<Budget>,
        parent_run_id: &str,
    ) -> (String, Arc<AtomicBool>) {
        let n = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = format!("d-{n}");
        let cancel = Arc::new(AtomicBool::new(false));
        let mut entries = self.entries.lock().expect("async delegates poisoned");
        entries.insert(
            handle.clone(),
            AsyncDelegateEntry {
                handle: handle.clone(),
                session: session.to_string(),
                resume_token: None,
                budget,
                parent_run_id: parent_run_id.to_string(),
                profile: profile.to_string(),
                status: "running".into(),
                answer: None,
                error: None,
                child_run_id: None,
                seq: n,
                cancel: cancel.clone(),
            },
        );
        while entries.len() > Self::MAX_ENTRIES {
            // 按创建序（seq）淘汰最旧的已结束条目——BTreeMap 按 handle 字符串序迭代
            // （d-10 < d-2），不能直接用迭代序。
            let oldest_finished = entries
                .iter()
                .filter(|(_, e)| e.status != "running" && e.status != "cancelling")
                .min_by_key(|(_, e)| e.seq)
                .map(|(k, _)| k.clone());
            match oldest_finished {
                Some(k) => { entries.remove(&k); }
                None => break,
            }
        }
        let snapshot = Self::snapshot_locked(&entries);
        drop(entries);
        self.persist_after(snapshot);
        (handle, cancel)
    }

    /// 完结一个异步委派条目（answer/error 二选一）。生命周期 API：run_loop 与测试使用。
    pub fn finish(&self, handle: &str, child_run_id: Option<String>, answer: Option<String>, error: Option<String>) {
        let snapshot = {
            let mut entries = self.entries.lock().expect("async delegates poisoned");
            if let Some(e) = entries.get_mut(handle) {
                e.child_run_id = child_run_id;
                // 取消判定（双通道）：① 本 handle 被请求过取消（flag 置位）且以错误收场；
                // ② 嵌套异步——祖先 handle 被取消，本条目自己的 flag 没置位，但错误消息是
                //    Budget 取消路径的固定文案"run cancelled by parent"。
                //    字符串只匹配这一条固定消息，避免把恰好含 "cancelled" 的普通失败误标为已取消。
                let cancelled = error.is_some()
                    && (e.cancel.load(Ordering::SeqCst)
                        || error.as_deref().is_some_and(|m| m.contains("run cancelled by parent")));
                e.status = if cancelled {
                    "cancelled".into()
                } else if error.is_some() {
                    "failed".into()
                } else {
                    "finished".into()
                };
                e.answer = answer;
                e.error = error;
            }
            Self::snapshot_locked(&entries)
        };
        self.persist_after(snapshot);
    }

    /// handle 级取消：置位子树取消标记，子运行在下一步骤边界到点即停。
    fn request_cancel(&self, handle: &str) -> bool {
        let mut entries = self.entries.lock().expect("async delegates poisoned");
        match entries.get_mut(handle) {
            Some(e) if e.status == "running" => {
                e.status = "cancelling".into();
                e.cancel.store(true, Ordering::SeqCst);
                drop(entries);
                self.persist();
                true
            }
            _ => false,
        }
    }

    pub fn get(&self, handle: &str) -> Option<AsyncDelegateEntry> {
        self.entries.lock().expect("async delegates poisoned").get(handle).cloned()
    }
}

impl Default for AsyncDelegateRegistry {
    fn default() -> Self {
        AsyncDelegateRegistry {
            entries: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            next: AtomicU64::new(0),
            persistence: std::sync::Mutex::new(None),
        }
    }
}

/// 运行注册表：本基座进程内**全部活跃运行**（根运行 / 同步子 / 异步子 / 挂起）的
/// 可查询视图——多 Agent "运行注册表通用化"的落地：列举活跃运行、按 run_id 寻址。
/// start 登记为 running；终态（Finished/Failed）由 start/resume 的收尾摘除；
/// Suspended 保留（可恢复，resume 后转回 running）。
#[derive(Clone, Debug)]
pub struct RunInfo {
    pub run_id: String,
    pub profile: String,
    pub depth: u32,
    pub parent_run_id: Option<String>,
    pub session_id: String,
    /// running / suspended
    pub status: String,
    pub steps: u32,
    pub started_at_ms: u64,
    /// 该运行持有的预算（budget_grant 再协商的扣减/授予对象）。
    pub budget: Option<Arc<Budget>>,
    /// 控制面 `agent.cancel` 置位；步骤边界检查（协作式）。
    pub cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct RunRegistry {
    runs: std::sync::Mutex<std::collections::BTreeMap<String, RunInfo>>,
}

impl RunRegistry {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn register(&self, info: RunInfo) {
        self.runs.lock().expect("run registry poisoned").insert(info.run_id.clone(), info);
    }

    /// 步数推进（每次模型步调用，轻量锁）。
    pub fn touch(&self, run_id: &str, steps: u32) {
        if let Some(e) = self.runs.lock().expect("run registry poisoned").get_mut(run_id) {
            e.steps = steps;
        }
    }

    pub fn set_status(&self, run_id: &str, status: &str) {
        if let Some(e) = self.runs.lock().expect("run registry poisoned").get_mut(run_id) {
            e.status = status.to_string();
        }
    }

    /// 终态摘除（Finished/Failed）。挂起运行**不摘**——它们仍可寻址/恢复。
    pub fn remove(&self, run_id: &str) {
        self.runs.lock().expect("run registry poisoned").remove(run_id);
    }

    pub fn get(&self, run_id: &str) -> Option<RunInfo> {
        self.runs.lock().expect("run registry poisoned").get(run_id).cloned()
    }

    /// 控制面取消：置位该运行的取消标记；返回是否找到活跃运行。
    pub fn cancel(&self, run_id: &str) -> bool {
        let mut runs = self.runs.lock().expect("run registry poisoned");
        if let Some(e) = runs.get_mut(run_id) {
            e.cancel.store(true, Ordering::SeqCst);
            if e.status == "running" {
                e.status = "cancelling".to_string();
            }
            true
        } else {
            false
        }
    }

    /// 活跃运行（按启动序）。
    pub fn list(&self) -> Vec<RunInfo> {
        let mut v: Vec<RunInfo> = self.runs.lock().expect("run registry poisoned").values().cloned().collect();
        v.sort_by_key(|r| (r.started_at_ms, r.run_id.clone()));
        v
    }
}

/// RAII 计数 guard：异步 delegate 线程体无论正常返回还是 panic 都递减——
/// panic 泄漏计数会让 draining 白等 30 秒。
struct AsyncRunningGuard;

impl Drop for AsyncRunningGuard {
    fn drop(&mut self) {
        ASYNC_RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 测试钩子（仅 `test-hooks` feature 构建存在，默认关闭）：置位后**下一次**异步
/// delegate 的线程创建短路失败——spawn 失败路径（计数回退/条目标记 failed）无法用
/// 常规手段触发，真实 EAGAIN 依赖系统资源状态。
#[cfg(feature = "test-hooks")]
static FORCE_SPAWN_FAILURE: AtomicBool = AtomicBool::new(false);

/// 置位下一次异步 delegate 的 spawn 失败，返回的 guard 在 Drop 时复位标志——
/// 测试 panic/提前退出也不会把标志留给后续用例（避免跨用例污染）。
/// 标志被 spawn 消费时 swap(false) 已复位，guard 再清一次是幂等的。
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub struct SpawnFailureGuard;

#[cfg(feature = "test-hooks")]
impl Drop for SpawnFailureGuard {
    fn drop(&mut self) {
        FORCE_SPAWN_FAILURE.store(false, Ordering::SeqCst);
    }
}

/// 置位下一次异步 delegate 的 spawn 失败（测试专用；仅 `test-hooks` 构建存在）。
/// 返回的 guard **必须绑定**（`let _g = force_next_spawn_failure();`）——
/// 不绑定会在语句结束立即 Drop 清掉标志，注入静默失效。
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
#[must_use = "不绑定 guard 会在语句结束立刻复位标志,注入失效"]
pub fn force_next_spawn_failure() -> SpawnFailureGuard {
    FORCE_SPAWN_FAILURE.store(true, Ordering::SeqCst);
    SpawnFailureGuard
}

/// 取走一次强制失败请求：`test-hooks` 构建查标志，默认构建恒 false（无任何开销）。
#[cfg(feature = "test-hooks")]
fn take_forced_spawn_failure() -> bool {
    FORCE_SPAWN_FAILURE.swap(false, Ordering::SeqCst)
}

#[cfg(not(feature = "test-hooks"))]
fn take_forced_spawn_failure() -> bool {
    false
}

/// budget_grant 内置工具：预算再协商——父运行把自己预算的剩余步数**转入**异步子运行
/// 的独立预算（授予额用尽时追加，总上限不被突破）。仅父运行可调用；步数不足即报错。
pub struct BudgetGrantTool {
    delegates: Arc<AsyncDelegateRegistry>,
    runs: Arc<RunRegistry>,
}

impl BudgetGrantTool {
    pub fn new(delegates: Arc<AsyncDelegateRegistry>, runs: Arc<RunRegistry>) -> Self {
        BudgetGrantTool { delegates, runs }
    }
}

impl Tool for BudgetGrantTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "budget_grant".into(),
            description: "Grant additional steps to a running async delegate from your own remaining budget (budget renegotiation; total cap preserved). Only the parent run of the delegate may call this.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "handle": { "type": "string", "description": "Delegate handle (from delegate async=true)" },
                    "steps": { "type": "integer", "description": "Steps to transfer from your remaining budget" }
                },
                "required": ["handle", "steps"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 2000,
        }
    }

    fn invoke(&self, ctx: &CallCtx, args: &Value) -> crate::error::Result<ToolResult> {
        let Some(handle) = args.get("handle").and_then(Value::as_str) else {
            return Ok(ToolResult::error("missing required argument: handle"));
        };
        let Some(steps) = args.get("steps").and_then(Value::as_u64) else {
            return Ok(ToolResult::error("missing required argument: steps"));
        };
        if steps == 0 {
            return Ok(ToolResult::error("steps must be >= 1"));
        }
        // 调用方的预算来自运行注册表（start 时登记）
        let caller_budget = self
            .runs
            .get(ctx.run_id.as_str())
            .and_then(|r| r.budget.clone())
            .ok_or_else(|| ToolResult::error(format!("caller run '{}' has no registered budget", ctx.run_id)));
        let caller_budget = match caller_budget {
            Ok(b) => b,
            Err(e) => return Ok(e),
        };
        match self
            .delegates
            .grant_from_parent(handle, ctx.run_id.as_str(), steps as u32, &caller_budget)
        {
            Ok(remaining) => Ok(ToolResult::ok(format!(
                "granted {steps} step(s) to '{handle}'; delegate remaining budget now {remaining}"
            ))),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

/// 预算回收工具：父从异步子运行的未使用预算取回步数（`budget_grant` 的逆操作）。
/// 只回收未使用部分——子已消耗的步数不可追回；总上限语义与授予一致。
pub struct BudgetReclaimTool {
    delegates: Arc<AsyncDelegateRegistry>,
    runs: Arc<RunRegistry>,
}

impl BudgetReclaimTool {
    pub fn new(delegates: Arc<AsyncDelegateRegistry>, runs: Arc<RunRegistry>) -> Self {
        BudgetReclaimTool { delegates, runs }
    }
}

impl Tool for BudgetReclaimTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "budget_reclaim".into(),
            description: "Reclaim unused steps from an async delegate's budget back to your own (budget renegotiation; only unused steps can be reclaimed — consumed steps cannot be recovered). Only the parent run of the delegate may call this.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "handle": { "type": "string", "description": "Delegate handle (from delegate async=true)" },
                    "steps": { "type": "integer", "description": "Steps to reclaim (capped at the delegate's unused remaining)" }
                },
                "required": ["handle", "steps"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 2000,
        }
    }

    fn invoke(&self, ctx: &CallCtx, args: &Value) -> crate::error::Result<ToolResult> {
        let Some(handle) = args.get("handle").and_then(Value::as_str) else {
            return Ok(ToolResult::error("missing required argument: handle"));
        };
        let Some(steps) = args.get("steps").and_then(Value::as_u64) else {
            return Ok(ToolResult::error("missing required argument: steps"));
        };
        if steps == 0 {
            return Ok(ToolResult::error("steps must be >= 1"));
        }
        let caller_budget = self
            .runs
            .get(ctx.run_id.as_str())
            .and_then(|r| r.budget.clone())
            .ok_or_else(|| ToolResult::error(format!("caller run '{}' has no registered budget", ctx.run_id)));
        let caller_budget = match caller_budget {
            Ok(b) => b,
            Err(e) => return Ok(e),
        };
        match self.delegates.reclaim_from_child(handle, ctx.run_id.as_str(), steps as u32, &caller_budget) {
            Ok((taken, child_remaining, parent_remaining)) => Ok(ToolResult::ok(format!(
                "reclaimed {taken} step(s) from '{handle}' (requested {steps}); delegate remaining {child_remaining}, your remaining {parent_remaining}"
            ))),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

/// 基座重启恢复：把持久化快照里 running/cancelling 的异步子运行转为**挂起**状态
/// （合成暂停原因），使其可经标准 `agent.resume` 续跑——异步委派从"尽力而为"
/// 升级为"重启可恢复"。幂等：已挂起的跳过；恢复后登记进 RunRegistry 可寻址。
pub fn recover_interrupted_delegates(rt: &Runtime) {
    for e in rt.async_delegates.persisted_snapshot() {
        let status = e.get("status").and_then(Value::as_str).unwrap_or("");
        if status != "running" && status != "cancelling" {
            continue;
        }
        let Some(child_run_id) = e.get("child_run_id").and_then(Value::as_str).map(String::from) else {
            continue;
        };
        let session = e.get("session").and_then(Value::as_str).unwrap_or("").to_string();
        if session.is_empty() {
            continue;
        }
        let loaded = match rt.state.load(&child_run_id) {
            Ok(Some(st)) if st.status == RunStatus::Running => st,
            _ => continue,
        };
        let nonce = new_id("n");
        let mut st = loaded;
        st.status = RunStatus::Suspended;
        st.suspended = Some(crate::contracts::Suspension {
            reason: "base restarted during async delegation".to_string(),
            call_id: String::new(),
            tool: "async-delegate".to_string(),
            nonce: nonce.clone(),
        });
        if rt.state.save(&st).is_err() {
            continue;
        }
        rt.run_registry.register(RunInfo {
            run_id: child_run_id.clone(),
            profile: st.profile.clone(),
            depth: st.depth,
            parent_run_id: st.parent_run_id.clone(),
            session_id: st.session_id.clone(),
            status: "suspended".to_string(),
            steps: st.steps,
            started_at_ms: st.started_at_ms,
            budget: None,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        rt.bus.publish(Event::RunSuspended {
            run_id: child_run_id.clone(),
            reason: "base restarted during async delegation".into(),
        });
        let handle = e.get("handle").and_then(Value::as_str).unwrap_or("").to_string();
        rt.async_delegates.note_recovered(
            &handle,
            child_run_id.clone(),
            format!("{child_run_id}:{nonce}"),
            session,
        );
        crate::elog!("[recover] interrupted async delegate {handle} -> suspended (resume token issued)");
    }
}

/// delegate_result 内置工具：按 handle 查询异步 delegate 的状态与结果。
pub struct DelegateResultTool {
    registry: Arc<AsyncDelegateRegistry>,
}

impl DelegateResultTool {
    pub fn new(registry: Arc<AsyncDelegateRegistry>) -> Self {
        DelegateResultTool { registry }
    }
}

impl Tool for DelegateResultTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delegate_result".to_string(),
            description: "Poll or cancel an async delegate by handle. Without cancel: status=running until the sub-agent finishes, then its final answer. With cancel=true: the sub-agent stops at its next step boundary.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "handle": { "type": "string", "description": "Handle returned by async delegate" },
                    "cancel": { "type": "boolean", "description": "Set true to cancel the sub-agent at its next step boundary" }
                },
                "required": ["handle"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 2000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let Some(handle) = args.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
            return Ok(ToolResult::error("delegate_result requires a non-empty 'handle'"));
        };
        // handle 级取消：置位子树取消标记,子运行在下一步骤边界到点即停(协作式)
        if args.get("cancel").and_then(Value::as_bool).unwrap_or(false) {
            return match self.registry.request_cancel(handle) {
                true => Ok(ToolResult::ok(format!("cancel requested: {handle} (stops at next step boundary)"))),
                false => Ok(ToolResult::error(format!("handle '{handle}' is not running — nothing to cancel"))),
            };
        }
        let Some(entry) = self.registry.get(handle) else {
            // 进程重启后内存注册表已空：查持久化快照——中断的子运行给出恢复令牌。
            let persisted = self.registry.persisted_snapshot();
            if let Some(e) = persisted
                .iter()
                .find(|e| e.get("handle").and_then(Value::as_str) == Some(handle))
            {
                let child = e.get("child_run_id").and_then(Value::as_str).unwrap_or("");
                let token = e.get("resume_token").and_then(Value::as_str).unwrap_or("");
                let status = e.get("status").and_then(Value::as_str).unwrap_or("interrupted");
                return Ok(ToolResult::error(format!(
                    "status=interrupted (base restarted during async delegation) profile={} child_run_id={child} status={status} resume_token={token} — 用 agent.resume 携带该令牌续跑",
                    e.get("profile").and_then(Value::as_str).unwrap_or("?")
                )));
            }
            return Ok(ToolResult::error(format!("unknown delegate handle '{handle}'")));
        };
        let run_info = entry
            .child_run_id
            .as_deref()
            .map(|rid| format!(" child_run_id={rid}"))
            .unwrap_or_default();
        Ok(match entry.status.as_str() {
            "running" | "cancelling" => {
                ToolResult::ok(format!("status={} profile={}{}{}", entry.status, entry.profile, run_info,
                    if entry.status == "cancelling" { " (cancel requested)" } else { "" }))
            }
            "interrupted" => ToolResult::error(format!(
                "status=interrupted (base restarted during async delegation){run_info} resume_token={} — 用 agent.resume 携带该令牌续跑",
                entry.resume_token.as_deref().unwrap_or("")
            )),
            "cancelled" => ToolResult::error(format!(
                "status=cancelled{} error: {}", run_info, entry.error.unwrap_or_default())),
            "finished" => ToolResult::ok(format!("status=finished{} answer: {}", run_info, entry.answer.unwrap_or_default())),
            _ => ToolResult::error(format!("status=failed{} error: {}", run_info, entry.error.unwrap_or_default())),
        })
    }
}

/// 归档式逐轮摘要（§2.7.4 层 4 的"git-log 式保留脉络"）：从滚动窗口丢弃的
/// 消息里按 user 边界提炼每轮"目标 → 结论"一行摘要——丢弃段原文仍溢盘
/// （read_reference 可取回），摘要把**脉络**留在上下文里。无 user 边界
/// （丢弃段不含任何用户消息）时返回 None（没有可提炼的轮次结构）。
pub fn archived_rounds_digest(dropped: &[Message]) -> Option<String> {
    // 轮次切分：user 消息开启一轮；同一轮内的 tool_calls 归属该轮。
    let mut rounds: Vec<(String, Option<String>, usize)> = vec![]; // (goal, outcome, tool_calls)
    for m in dropped {
        match m.role {
            Role::User => {
                let text = m.text_projection();
                let goal = crate::engine::preview(text.lines().next().unwrap_or("").trim(), 48);
                rounds.push((goal, None, 0));
            }
            Role::Assistant => {
                let text = m.text_projection();
                let outcome = text.lines().last().unwrap_or("").trim().to_string();
                let n = rounds.len();
                if n == 0 {
                    continue; // 丢弃段以 assistant 开头且无 user 边界——跳过
                }
                if !outcome.is_empty() {
                    rounds[n - 1].1 = Some(outcome);
                }
                rounds[n - 1].2 += m.tool_calls.len();
            }
            Role::Tool => {
                if let Some(r) = rounds.last_mut() {
                    r.2 += 1;
                }
            }
            Role::System => {}
        }
    }
    if rounds.is_empty() {
        return None;
    }
    const MAX_DIGEST_ROUNDS: usize = 20;
    let mut lines = vec!["[archived rounds]".to_string()];
    let shown = rounds.len().min(MAX_DIGEST_ROUNDS);
    for (i, (goal, outcome, tools)) in rounds.iter().enumerate().take(shown) {
        let outcome = outcome
            .as_deref()
            .map(|s| crate::engine::preview(s, 48))
            .unwrap_or_else(|| "(无结论)".to_string());
        lines.push(format!("#{i} 目标: {goal} → 结论: {outcome} (tools {tools})"));
    }
    if rounds.len() > MAX_DIGEST_ROUNDS {
        lines.push(format!("…(另有 {} 轮，原文见引用)", rounds.len() - MAX_DIGEST_ROUNDS));
    }
    Some(lines.join("\n"))
}

/// 验证子运行的输入（PASS 协议与评审门一致：验收通过以 PASS 开头）。
fn verifier_input(expect: &str, child_answer: &str) -> String {
    format!(
        "验证以下\"结果\"是否满足\"验收标准\"。\n验收标准: {expect}\n---\n结果:\n{child_answer}\n---\n只回答一行：满足以 PASS 开头；不满足以 FAIL 开头并给一句理由。"
    )
}

/// 运行验证子运行，返回 (passed, verdict)。启动/运行失败 → Err（委派答案不丢，
/// 结果标注 verification unavailable——验证失败≠结果无效，是否重做由父模型决定）。
#[allow(clippy::too_many_arguments)]
fn run_verifier(
    rt: &Runtime,
    parent_run_id: &str,
    depth: u32,
    budget: &Budget,
    session: &str,
    roles: &[String],
    verifier_profile: &str,
    expect: &str,
    child_answer: &str,
) -> std::result::Result<(bool, String), String> {
    let child = start(
        rt,
        RunRequest {
            input: verifier_input(expect, child_answer),
            profile: Some(verifier_profile.to_string()),
            session_id: Some(session.to_string()),
            roles: vec![],
            parent: Some(Parent {
                run_id: parent_run_id.to_string(),
                depth: depth + 1,
                budget: budget.clone(),
                roles: roles.to_vec(),
            }),
            // 子运行不续接会话历史：历史由父运行持有，子运行只回最终答案。
            continue_session: false,
        },
    );
    match child {
        Ok(c) if c.status == RunStatus::Finished => {
            let verdict = c.answer.unwrap_or_else(|| "(empty verdict)".into());
            let passed = verdict.trim_start().starts_with("PASS");
            Ok((passed, verdict))
        }
        Ok(c) => Err(format!("verifier ended in status {:?}", c.status)),
        Err(e) => Err(e.to_string()),
    }
}

fn verification_note(passed: bool, verifier_profile: &str, verdict: &str) -> String {
    if passed {
        format!("[verification: PASS ({verifier_profile})]")
    } else {
        format!("[verification FAILED by {verifier_profile}; verdict: {}]", crate::engine::preview(verdict, 300))
    }
}

fn delegate_spec() -> ToolSpec {
    ToolSpec {
        name: DELEGATE.to_string(),
        description: "Run a sub-agent with its own context and return only its final answer. Optionally verify the result with a verifier sub-run (PASS protocol).".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "profile": { "type": "string" },
                "input": { "type": "string" },
                "verify": {
                    "type": "object",
                    "description": "Optional verification: a verifier sub-run reviews the answer against 'expect' (reply starting with PASS = satisfied). The result is annotated [verification: PASS|FAILED]; cost is charged to the delegating budget (async: the delegate's own budget).",
                    "properties": {
                        "profile": { "type": "string", "description": "Verifier profile (use a different profile than the worker to avoid self-review bias)" },
                        "expect": { "type": "string", "description": "Acceptance criteria" }
                    },
                    "required": ["profile", "expect"]
                }
            },
            "required": ["profile", "input"]
        }),
        side_effect: SideEffect::Read,
        timeout_ms: 0,
    }
}

/// 工具索引模式阈值：超过此数自动降级为"只暴露名称+描述"（§4.4）。
/// 外部参考：Cursor 公开分享该模式使其 MCP 工具 token 消耗减少 46.9%（未在本项目复测）。
const TOOL_INDEX_THRESHOLD: usize = 20;

/// 本次运行可见的工具：已注册的工具加上 `delegate`，按 profile 白名单过滤，
/// 再隐藏被权限策略明确拒绝（Deny）的工具——RBAC 的"看不见即不可用"。
/// 超过阈值时自动切换索引模式（只带 name+description，schema 置空）。
fn specs_for(rt: &Runtime, profile: &crate::engine::registry::manifest::Profile, ctx: &CallCtx) -> Vec<ToolSpec> {
    let mut specs = rt.tools.specs();
    specs.push(delegate_spec());
    specs.retain(|s| guard::tool_allowed(profile, &s.name));
    specs.retain(|s| !matches!(rt.policy.check(ctx, s, &serde_json::Value::Null), crate::contracts::Decision::Deny(_)));
    // 索引模式（§4.4）：工具太多时只暴露 name+description，完整参数经 tool_detail 按需取。
    if specs.len() > TOOL_INDEX_THRESHOLD {
        for spec in specs.iter_mut() {
            if spec.name == "tool_detail" { continue; }  // 取详情工具自身保持完整(否则死循环:取详情也要取详情)
            spec.parameters = serde_json::json!({"type": "object", "properties": {}});
            spec.description = format!("{} (use tool_detail for full parameters)", spec.description);
        }
    }
    specs
}

/// 开始一次新运行并驱动到结束或挂起。
pub fn start(rt: &Runtime, req: RunRequest) -> Result<RunState> {
    start_with_run_id(rt, req, new_id("r"))
}

/// 显式指定 run_id 的启动：异步委派线程用它**预生成** child_run_id——
/// 子运行取消/失败走 Err 路径拿不到 RunState，delegate_result 仍能凭
/// run_id 回放/归因子运行（否则 cancelled 条目没有 child_run_id）。
pub(crate) fn start_with_run_id(rt: &Runtime, req: RunRequest, run_id: String) -> Result<RunState> {
    let profile_name = req.profile.clone().unwrap_or_else(|| "default".to_string());
    rt.profile(&profile_name)?;
    let (parent_run_id, depth, budget, inherited_roles) = match &req.parent {
        Some(p) => (Some(p.run_id.clone()), p.depth, p.budget.clone(), p.roles.clone()),
        None => (None, 0, Budget::with_limits(
            rt.limits.total_steps,
            rt.limits.run_timeout_ms,
            if rt.limits.max_tokens_per_run == 0 { u64::MAX } else { rt.limits.max_tokens_per_run },
            if rt.limits.max_cost_usd_per_run <= 0.0 { u64::MAX } else {
                (rt.limits.max_cost_usd_per_run * 1_000_000.0).round() as u64
            },
        ), vec![]),
    };
    // run 级 hook:before_run 拦截(配额/黑名单/内容准入)——在一切状态构造之前。
    {
        let pre_ctx = CallCtx {
            session_id: req.session_id.clone().unwrap_or_default(),
            run_id: String::new(),
            call_id: String::new(),
            trace_id: req.session_id.clone().unwrap_or_default(),
            roles: vec![],
        };
        hooks_before_run(rt, &pre_ctx, &req.input)?;
        crate::engine::guardrails::check_all(
            &rt.guardrails,
            &pre_ctx,
            GuardrailStage::Input,
            &json!({ "input": req.input }),
        )?;
    }

    // 主体角色 = 入口/父运行携带的身份 ∪ profile 指派（去重，保持顺序）。
    let mut roles = inherited_roles;
    for r in req.roles.iter().chain(rt.profile(&profile_name)?.roles.iter()) {
        if !roles.contains(r) {
            roles.push(r.clone());
        }
    }
    let mut notes = match &rt.memory {
        Some(m) => m.recall(&req.input)?,
        None => vec![],
    };
    // 记忆读取 hook:出站过滤(脱敏/租户隔离)——注入上下文前的最后一道。
    {
        let mem_ctx = CallCtx {
            session_id: req.session_id.clone().unwrap_or_default(),
            run_id: String::new(),
            call_id: String::new(),
            trace_id: req.session_id.clone().unwrap_or_default(),
            roles: vec![],
        };
        hooks_on_memory_read(rt, &mem_ctx, &req.input, &mut notes);
    }
    let session_id = req.session_id.clone().unwrap_or_else(|| new_id("s"));
    // 会话续接：只加载消息历史，不加载上一轮的检查点/预算/游标——新 run 从自己的
    // 输入开始，历史只作为上下文。continue_session=false 时保持旧的独立 run 行为。
    if req.continue_session && !rt.state.supports_sessions() {
        return Err(AgentError::Storage(
            "state_store does not support session history (continue_session)".to_string(),
        ));
    }
    let mut messages = if req.continue_session {
        rt.state.load_session(&session_id)?.map(|s| s.messages).unwrap_or_default()
    } else {
        vec![]
    };
    messages.push(Message::user(&req.input));
    let mut state = RunState {
        run_id: run_id.clone(),
        parent_run_id,
        session_id,
        profile: profile_name,
        depth,
        input: req.input.clone(),
        messages,
        notes,
        steps: 0,
        cursor: Cursor::AwaitModel,
        status: RunStatus::Running,
        pending_calls: vec![],
        answer: None,
        suspended: None,
        approved_call: None,
        roles,
        todos: vec![],
        revisions: 0,
        output_retries: 0,
        used_tokens: 0,
        used_cost_micros: 0,
        started_at_ms: now_ms(),
        continue_session: req.continue_session,
        state_version: crate::contracts::RUN_STATE_VERSION,
        failure: None,
    };
    let cancel = Arc::new(AtomicBool::new(false));
    budget.add_cancel(cancel.clone());
    rt.run_registry.register(RunInfo {
        run_id: run_id.clone(),
        profile: state.profile.clone(),
        depth,
        parent_run_id: state.parent_run_id.clone(),
        session_id: state.session_id.clone(),
        status: "running".to_string(),
        steps: 0,
        started_at_ms: state.started_at_ms,
        budget: Some(Arc::new(budget.clone())),
        cancel,
    });
    rt.metrics.runs_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    rt.bus.publish(Event::RunStarted {
        run_id: state.run_id.clone(),
        parent_run_id: state.parent_run_id.clone(),
        session_id: state.session_id.clone(),
        profile: state.profile.clone(),
    });
    if let Some(p) = &rt.planner {
        let steps = p.plan(&req.input)?;
        rt.trace(&ctx_of(&state), "plan", &format!("{} step(s)", steps.len()));
        // plan-then-execute：分解结果作为初始待办（>1 步才种，noop 单步不产生噪声）。
        if steps.len() > 1 {
            let items: Vec<TodoItem> = steps
                .into_iter()
                .map(|text| TodoItem { text, status: TodoStatus::Pending })
                .collect();
            rt.bus.publish(Event::TodoUpdated { run_id: state.run_id.clone(), pending: items.len(), in_progress: 0, done: 0 });
            state.todos = items.clone();
            rt.todos.set(&state.run_id, items)?;
        }
    }
    rt.state.save(&state)?;
    let drive_result = drive(rt, &mut state, &budget);
    // 收尾：挂起保留（可寻址/可恢复），终态摘除。Err 路径同样摘除（fail() 已发布事件）。
    if state.status == RunStatus::Suspended {
        rt.run_registry.set_status(&run_id, "suspended");
        rt.run_registry.touch(&run_id, state.steps);
    } else {
        rt.run_registry.remove(&run_id);
    }
    drive_result?;
    Ok(state)
}

/// 恢复一个挂起的运行。`approve = false` 时该次工具调用以"未获批准"收场，运行继续。
pub fn resume(rt: &Runtime, token: &str, approve: bool) -> Result<RunState> {
    let (run_id, nonce) = token
        .split_once(':')
        .ok_or_else(|| AgentError::Stopped("malformed resume token".to_string()))?;
    let mut state = rt
        .state
        .load(run_id)?
        .ok_or_else(|| AgentError::Stopped(format!("unknown run '{run_id}'")))?;
    if state.status != RunStatus::Suspended {
        return Err(AgentError::Stopped(format!("run '{run_id}' is not suspended")));
    }
    let susp = state.suspended.clone().ok_or_else(|| AgentError::Stopped("run has no suspension".to_string()))?;
    if susp.nonce != nonce {
        return Err(AgentError::Stopped("invalid resume token".to_string()));
    }

    state.suspended = None;
    state.status = RunStatus::Running;
    rt.todos.set(&state.run_id, state.todos.clone())?;
    rt.bus.publish(Event::RunResumed { run_id: state.run_id.clone(), approved: approve });
    {
        let rctx = CallCtx {
            session_id: state.session_id.clone(),
            run_id: state.run_id.clone(),
            call_id: String::new(),
            trace_id: state.session_id.clone(),
            roles: state.roles.clone(),
        };
        for hook in &rt.hooks {
            hook.on_resume(&rctx, approve);
        }
    }
    if approve {
        state.approved_call = Some(susp.call_id);
    } else {
        state.messages.push(Message::tool_result(&susp.call_id, "not approved by user"));
        if let Cursor::RunTools { next } = state.cursor {
            state.cursor = Cursor::RunTools { next: next + 1 };
        }
    }
    rt.state.save(&state)?;

    // 预算不随检查点保存：步数按"总步数减去已用步数"重新计算；
    // 时限按检查点里的开始时间扣掉已流逝的部分（旧检查点无 started_at_ms 时不限时）——
    // 否则一次恢复就重新拿到完整的 run_timeout_ms，总时限形同虚设。
    let remaining_ms = if rt.limits.run_timeout_ms > 0 && state.started_at_ms > 0 {
        let elapsed = now_ms().saturating_sub(state.started_at_ms);
        if elapsed >= rt.limits.run_timeout_ms {
            return Err(AgentError::Stopped(format!(
                "run '{}' exceeded its time budget ({} ms) and cannot be resumed",
                state.run_id, rt.limits.run_timeout_ms
            )));
        }
        rt.limits.run_timeout_ms - elapsed
    } else {
        rt.limits.run_timeout_ms
    };
    let token_limit = if rt.limits.max_tokens_per_run == 0 {
        u64::MAX
    } else {
        rt.limits.max_tokens_per_run.saturating_sub(state.used_tokens)
    };
    let cost_limit = if rt.limits.max_cost_usd_per_run <= 0.0 {
        u64::MAX
    } else {
        ((rt.limits.max_cost_usd_per_run * 1_000_000.0).round() as u64).saturating_sub(state.used_cost_micros)
    };
    let budget = Budget::with_limits(
        rt.limits.total_steps.saturating_sub(state.steps),
        remaining_ms,
        token_limit,
        cost_limit,
    );
    // 恢复后的运行必须继续响应控制面 `agent.cancel`：沿用挂起前的取消标记
    // （挂起期间已置位的取消也保留——恢复后第一步就停）. 基座重启后 registry
    // 里可能没有条目，此时补建一条（否则 cancel 永远找不到这个 run）。
    let cancel = rt
        .run_registry
        .get(&state.run_id)
        .map(|info| info.cancel.clone())
        .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
    budget.add_cancel(cancel.clone());
    rt.run_registry.register(RunInfo {
        run_id: state.run_id.clone(),
        profile: state.profile.clone(),
        depth: state.depth,
        parent_run_id: state.parent_run_id.clone(),
        session_id: state.session_id.clone(),
        status: "running".to_string(),
        steps: state.steps,
        started_at_ms: state.started_at_ms,
        budget: Some(Arc::new(budget.clone())),
        cancel,
    });
    // 挂起期间已被取消：恢复后不再执行已批准的工具，直接按取消收场。
    if budget.cancelled() {
        rt.run_registry.remove(&state.run_id);
        return fail(rt, &mut state, AgentError::Stopped("run cancelled".to_string()))
            .map(|()| state);
    }
    let drive_result = drive(rt, &mut state, &budget);
    if state.status == RunStatus::Suspended {
        rt.run_registry.set_status(&state.run_id, "suspended");
        rt.run_registry.touch(&state.run_id, state.steps);
    } else {
        rt.run_registry.remove(&state.run_id);
    }
    drive_result?;
    Ok(state)
}

fn fail(rt: &Runtime, state: &mut RunState, err: AgentError) -> Result<()> {
    rt.metrics.runs_failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    hooks_after_run(rt, &ctx_of(state), state);
    state.status = RunStatus::Failed;
    state.failure = Some(err.to_string());
    rt.bus.publish(Event::RunFailed { run_id: state.run_id.clone(), reason: err.to_string() });
    let _ = rt.state.save(state);
    rt.todos.cleanup(&state.run_id);
    Err(err)
}

fn drive(rt: &Runtime, state: &mut RunState, budget: &Budget) -> Result<()> {
    // 已归档溢盘的丢弃前缀条数：避免多步连续超预算时重复溢盘同一前缀并在 notes 里追加重复摘要。
    let mut archived_dropped_count: usize = 0;
    loop {
        match state.cursor.clone() {
            Cursor::Done => return Ok(()),

            Cursor::AwaitModel => {
                let profile = rt.profile(&state.profile)?;
                if let Some(reason) = guard::check_step(&profile, state, budget) {
                    return fail(rt, state, AgentError::Stopped(reason));
                }
                state.steps += 1;
                budget.spend_step();
                rt.run_registry.touch(&state.run_id, state.steps);

                let ctx = ctx_of(state);
                let ctx_budget = if rt.limits.context_budget == 0 {
                    usize::MAX
                } else {
                    // 任务相关性(§2.7.5):不同任务类型应保留不同维度——
                    // depth 给更高预算(完整证据链),breadth 基准,inspiration 上浮(保留灵感触发点)。
                    let base = rt.limits.context_budget as usize;
                    match profile.compression.unwrap_or_default() {
                        crate::engine::registry::manifest::CompressionMode::Depth => base * 3 / 2,
                        crate::engine::registry::manifest::CompressionMode::Inspiration => base * 5 / 4,
                        crate::engine::registry::manifest::CompressionMode::Breadth => base,
                    }
                };
                // 当前计划始终可见：注入为第一条笔记（内容是策略，注入是机制）。
                let mut notes = state.notes.clone();
                if let Some(plan) = rt.todos.note(&state.run_id) {
                    notes.insert(0, plan);
                }
                // 私有收件箱自动投递：to=<本 run_id> 的定向消息在下一组装周期
                // 以消息形式进入历史（消费即清除——真信箱语义）。
                if let Ok(inbox) = rt.team_notes.take_inbox(&state.session_id, &state.run_id) {
                    for (from, text) in inbox {
                        state.messages.push(Message::user(format!(
                            "[inbox] 来自 {from} 的定向消息：{text}（可用 team_note_write to=\"{from}\" 回复）"
                        )));
                    }
                }
                // Skills 目录（§2.5 渐进披露）：常驻的 name+description 索引。
                // 正文经 skill_load 工具按需加载。
                if let Some(catalog) = skill_catalog(rt) {
                    notes.insert(0, catalog);
                }
                // Agent 状态栏（§2.6）：作为最后一条消息追加（不改已有前缀，KV Cache 友好），
                // 每步生成、零模型调用成本。
                let llm = rt.llm_for(&profile);
                // 优先带任务目标的组装(上下文感知压缩需要"为什么压缩"——run 的 input 即查询意图);
                // 非 layered 实现走普通 assemble。组装失败 = 该 run 失败(required 扩展的
                // fail-closed 语义在这里落地)。
                let assembled = if let Some(ta) = rt.task_context.as_ref() {
                    match ta.assemble_for_task_with_ctx(
                        &ctx,
                        profile.system_prompt.as_deref(),
                        &state.messages,
                        &notes,
                        ctx_budget,
                        &state.input,
                    ) {
                        Ok(a) => a,
                        Err(e) => return fail(rt, state, e),
                    }
                } else {
                    match rt.context.assemble_with_ctx(
                        &ctx,
                        profile.system_prompt.as_deref(),
                        &state.messages,
                        &notes,
                        ctx_budget,
                    ) {
                        Ok(a) => a,
                        Err(e) => return fail(rt, state, e),
                    }
                };
                if assembled.compressed() {
                    if assembled.dropped.len() > archived_dropped_count {
                        // 只对新增被丢弃片段溢盘并记录归档摘要，避免多步连续超预算时重复写盘与 notes 膨胀。
                        let newly_dropped = &assembled.dropped[archived_dropped_count..];
                        let text = newly_dropped
                            .iter()
                            .map(|m| m.content.as_str())
                            .collect::<Vec<_>>()
                            .join("\n");
                        let count = newly_dropped.len();
                        match rt.blobs.spill(&text) {
                            Ok(reference) => {
                                archived_dropped_count = assembled.dropped.len();
                                // 归档式逐轮摘要（git-log 式脉络）：丢弃原文溢盘的同时，
                                // 把每轮"目标 → 结论"提炼成行留在 notes——模型不取回
                                // 原文也能看到历史走向。
                                let digest = archived_rounds_digest(newly_dropped)
                                    .map(|d| format!("{d}\n\n"))
                                    .unwrap_or_default();
                                let note = format!(
                                    "{digest}{count} older messages were dropped by the context window; full text stored as reference {}; use read_reference with {{\"id\":\"{}\"}} to view",
                                    reference.id, reference.id
                                );
                                // 跨 resume 幂等：相同引用已在 notes 中则不重复追加。
                                if !state.notes.iter().any(|n| n.contains(&reference.id)) {
                                    state.notes.push(note);
                                }
                            }
                            Err(e) => eprintln!("[context] spill of dropped messages failed: {e}"),
                        }
                    }
                    rt.bus.publish(Event::ContextCompressed {
                        run_id: state.run_id.clone(),
                        step: state.steps,
                        trimmed_tool_results: assembled.trimmed_tool_results,
                        dropped_messages: assembled.dropped_messages,
                    });
                }
                // 状态栏经独立字段传输（§2.6）：不进对话历史，
                // 每步变化不影响增量传输的前缀匹配与 KV Cache。
                let response_format = profile.output_schema.as_ref().map(|schema| ResponseFormat {
                    name: format!("{}_output", state.profile),
                    schema: schema.clone(),
                    strict: true,
                });
                let mut req = LlmRequest {
                    messages: assembled.messages,
                    tools: specs_for(rt, &profile, &ctx),
                    status_bar: Some(status_block(rt, state)),
                    params: profile.model_params.clone(),
                    response_format,
                };
                // 增量文本发布成 llm_delta 事件；非流式实现也会经默认路径发一条完整增量。
                // 有 guardrails 或结构化输出要求时先缓冲：检查通过后才放行，避免无效内容先流到前端。
                // 上下文级 + LLM 级 hook:原地改写(零拷贝——无 hook 时零开销)。
                hooks_on_context(rt, &ctx, &mut req)?;
                hooks_before_llm_mut(rt, &ctx, &mut req);
                let stream_guarded = !rt.guardrails.is_empty() || profile.output_schema.is_some();
                let mut streamed: Vec<LlmDelta> = Vec::new();
                let llm_started = Instant::now();
                let (mut msg, total_tokens, usage, finish_reason, structured) = {
                    let run_id = state.run_id.clone();
                    let step = state.steps;
                    let bus = rt.bus.clone();
                    let mut on_delta = |delta: LlmDelta| -> Result<()> {
                        if stream_guarded {
                            streamed.push(delta);
                        } else {
                            publish_llm_delta(&bus, &run_id, step, delta);
                        }
                        Ok(())
                    };
                    match llm.complete_stream_events(&ctx, &req, &mut on_delta) {
                        Ok(r) => (r.message, r.total_tokens, r.usage, r.finish_reason, r.structured),
                        Err(e) => return fail(rt, state, e),
                    }
                };
                let llm_duration_ms = llm_started.elapsed().as_millis() as u64;
                let total_tokens = usage
                    .as_ref()
                    .map(|u| u.total_tokens)
                    .filter(|t| *t > 0)
                    .unwrap_or(total_tokens);
                let (prompt_tokens, completion_tokens, cached_tokens) = usage
                    .as_ref()
                    .map(|u| (u.prompt_tokens, u.completion_tokens, u.cached_tokens))
                    .unwrap_or((0, 0, 0));
                let cost_micros = usage
                    .as_ref()
                    .map(|u| usage_cost_micros(u, profile.pricing.as_ref()))
                    .unwrap_or(0);
                budget.spend_usage(total_tokens, cost_micros);
                state.used_tokens = state.used_tokens.saturating_add(total_tokens);
                state.used_cost_micros = state.used_cost_micros.saturating_add(cost_micros);
                rt.metrics.llm_calls_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if total_tokens > 0 {
                    rt.metrics.llm_tokens_total.fetch_add(total_tokens, std::sync::atomic::Ordering::Relaxed);
                }
                if cost_micros > 0 {
                    rt.metrics.llm_cost_micros_total.fetch_add(cost_micros, std::sync::atomic::Ordering::Relaxed);
                }
                // 即使 provider 未上报 tokens 也发事件：duration_ms 对延迟排障有价值。
                rt.bus.publish(Event::LlmUsage {
                    run_id: state.run_id.clone(),
                    step: state.steps,
                    total_tokens,
                    duration_ms: llm_duration_ms,
                    prompt_tokens,
                    completion_tokens,
                    cached_tokens,
                    cost_micros,
                });
                if let Err(e) = crate::engine::guardrails::check_all(
                    &rt.guardrails,
                    &ctx,
                    GuardrailStage::LlmOutput,
                    &json!({ "text": msg.content, "tool_calls": msg.tool_calls }),
                ) {
                    return fail(rt, state, e);
                }
                // 结构化输出：只在最终答案上校验；失败给一次纠正轮。
                if msg.tool_calls.is_empty() {
                    if let Some(schema) = &profile.output_schema {
                        let candidate = structured
                            .clone()
                            .or_else(|| serde_json::from_str::<Value>(&msg.content).ok());
                        let verdict = match &candidate {
                            Some(v) => crate::engine::schema::validate(schema, v),
                            None => Err("response is not valid JSON".to_string()),
                        };
                        match verdict {
                            Ok(()) => {
                                if let Some(v) = candidate {
                                    msg.content = serde_json::to_string(&v)?;
                                }
                            }
                            Err(err) => {
                                let correction = format!(
                                    "Your previous response did not match the required JSON schema: {err}. \
                                     Return ONLY one JSON value that matches this schema:\n{}\nPrevious response:\n{}",
                                    serde_json::to_string(schema).unwrap_or_default(),
                                    crate::engine::preview(&msg.content, 2000),
                                );
                                if state.output_retries < 1 {
                                    state.output_retries += 1;
                                    state.messages.push(msg.clone());
                                    state.messages.push(Message::user(correction));
                                    state.cursor = Cursor::AwaitModel;
                                    rt.state.save(state)?;
                                    continue;
                                }
                                return fail(rt, state, AgentError::Structured(format!(
                                    "output did not match schema after {} retry: {err}",
                                    state.output_retries
                                )));
                            }
                        }
                    }
                }
                if stream_guarded {
                    for delta in streamed {
                        publish_llm_delta(&rt.bus, &state.run_id, state.steps, delta);
                    }
                }
                hooks_after_llm(rt, &ctx, &req, &LlmResponse {
                    message: msg.clone(),
                    total_tokens,
                    usage: usage.clone(),
                    finish_reason: finish_reason.clone(),
                    structured: structured.clone(),
                });
                rt.trace(&ctx, "llm", &format!("provider={} step={}", llm.name(), state.steps));
                rt.bus.publish(Event::LlmResponded {
                    run_id: state.run_id.clone(),
                    step: state.steps,
                    text: msg.content.clone(),
                    tool_calls: msg.tool_calls.len(),
                });
                state.messages.push(msg.clone());

                if msg.tool_calls.is_empty() {
                    // 反思评审门：profile 配置了 review 时，答案先经 critic 子运行审查；
                    // 未通过则把反馈作为修订指令回填，回到模型继续；次数由 max_revisions 硬顶。
                    if let Some(review) = profile.review.clone() {
                        if state.revisions < review.max_revisions {
                            let critique = delegate(
                                rt,
                                state,
                                budget,
                                &crate::contracts::ToolCall {
                                    id: new_id("rv"),
                                    name: DELEGATE.to_string(),
                                    arguments: json!({
                                        "profile": review.critic,
                                        "input": format!(
                                            "原任务：{}\n\n待审查的回答：{}\n\n请审查该回答是否正确、完整。若认可，你的回答必须以 PASS 开头；否则给出具体的修订反馈。",
                                            state.input, msg.content
                                        ),
                                    }),
                                },
                            );
                            let passed = critique.content.trim().to_uppercase().starts_with("PASS");
                            rt.bus.publish(Event::ReviewLooped {
                                run_id: state.run_id.clone(),
                                revision: state.revisions + 1,
                                passed,
                            });
                            if !passed {
                                state.revisions += 1;
                                state.messages.push(Message::user(format!(
                                    "评审反馈（第 {} 轮）：{}\n\n请根据反馈修订对原任务的回答。",
                                    state.revisions, critique.content
                                )));
                                state.cursor = Cursor::AwaitModel;
                                rt.state.save(state)?;
                                continue;
                            }
                        }
                    }
                    // profile.eval：答案产出后自动评测；require_pass 未通过 → 该 run 失败。
                    // `judge:<标准>` 前缀走 LLM-as-judge（与 eval CLI 同语义），其余交 evaluator 槽位。
                    if let Some(cfg) = &profile.eval {
                        let (passed, detail) = if let Some(criteria) = cfg.expect.strip_prefix("judge:") {
                            let judge_req = LlmRequest {
                                messages: vec![Message::user(format!(
                                    "你是严格的评审。根据评判标准判断回答是否合格。\n只输出 PASS 或 FAIL 开头，随后一行给出理由。\n\n任务输入：{}\n评判标准：{}\n回答：{}",
                                    state.input, criteria.trim(), msg.content
                                ))],
                                tools: vec![],
                                status_bar: None,
                                params: None,
                                response_format: None,
                            };
                            let started = std::time::Instant::now();
                            match llm.complete(&ctx, &judge_req) {
                                Ok(resp) => {
                                    let total_tokens = resp.usage.as_ref().map(|u| u.total_tokens)
                                        .filter(|t| *t > 0).unwrap_or(resp.total_tokens);
                                    let cost_micros = resp.usage.as_ref()
                                        .map(|u| usage_cost_micros(u, profile.pricing.as_ref()))
                                        .unwrap_or(0);
                                    budget.spend_usage(total_tokens, cost_micros);
                                    state.used_tokens = state.used_tokens.saturating_add(total_tokens);
                                    state.used_cost_micros = state.used_cost_micros.saturating_add(cost_micros);
                                    rt.metrics.llm_calls_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    if total_tokens > 0 {
                                        rt.metrics.llm_tokens_total.fetch_add(total_tokens, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    if cost_micros > 0 {
                                        rt.metrics.llm_cost_micros_total.fetch_add(cost_micros, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    if total_tokens > 0 || cost_micros > 0 {
                                        rt.bus.publish(Event::LlmUsage {
                                            run_id: state.run_id.clone(),
                                            step: state.steps,
                                            total_tokens,
                                            duration_ms: started.elapsed().as_millis() as u64,
                                            prompt_tokens: resp.usage.as_ref().map(|u| u.prompt_tokens).unwrap_or(0),
                                            completion_tokens: resp.usage.as_ref().map(|u| u.completion_tokens).unwrap_or(0),
                                            cached_tokens: resp.usage.as_ref().map(|u| u.cached_tokens).unwrap_or(0),
                                            cost_micros,
                                        });
                                    }
                                    let passed = resp.message.content.trim().to_uppercase().starts_with("PASS");
                                    (passed, format!("judge: {}", resp.message.content.lines().next().unwrap_or("")))
                                }
                                Err(e) => (false, format!("judge unavailable: {e}")),
                            }
                        } else {
                            match rt.evaluator.as_ref() {
                                Some(ev) => {
                                    let r = ev.evaluate(&cfg.expect, &msg.content);
                                    (r.passed, r.detail)
                                }
                                None => (false, "evals slot is disabled".to_string()),
                            }
                        };
                        rt.bus.publish(Event::EvalCompleted {
                            run_id: state.run_id.clone(),
                            passed,
                            detail: detail.clone(),
                            answer_preview: crate::engine::preview(&msg.content, 120),
                        });
                        if cfg.require_pass && !passed {
                            return fail(rt, state, AgentError::Stopped(format!("eval gate failed: {detail}")));
                        }
                    }
                    state.answer = Some(msg.content.clone());
                    state.cursor = Cursor::Done;
                    state.status = RunStatus::Finished;
                    if state.depth == 0 {
                        if let Some(m) = &rt.memory {
                            let mem_ctx = ctx.clone();
                            if hooks_on_memory_write(rt, &mem_ctx, crate::contracts::MemorySource::Engine, "last_answer", &msg.content).is_ok() {
                                m.remember("last_answer", &msg.content)?;
                            }
                        }
                    }
                    state.todos = rt.todos.get(&state.run_id);
                    // 经验沉淀闭环（§9.2）：成功的非平凡 run 自动存经验。
                    // 优先写入记忆系统(memory_read tag=experience 可检索);未启用时回退会话草稿区。
                    if crate::engine::experience::should_memorialize(state) {
                        let text = crate::engine::experience::experience_text(state);
                        match &rt.memory_store {
                            Some(mem) => {
                                if hooks_on_memory_write(rt, &ctx, crate::contracts::MemorySource::Experience, "experience", &text).is_err() {
                                    // 隐私策略拒绝本次沉淀
                                } else {
                                    let rec = crate::engine::memory::MemoryRecord::enhanced(
                                        &text, vec!["experience".to_string()]);
                                    if let Err(e) = mem.store(&rec) {
                                        eprintln!("[experience] memory store failed: {e}");
                                    }
                                }
                            }
                            None => {
                                let _ = rt.state.scratch_put(
                                    &state.session_id, "experience",
                                    serde_json::json!({"text": text, "tags": ["experience"]}));
                            }
                        }
                    }
                    // 会话历史写回：只有显式 continue_session 的 run 参与。
                    // 失败按 state_store 的 fail-closed 语义处理，避免"看起来持久化了、
                    // 实际下一轮丢历史"的静默错误。
                    if state.continue_session {
                        let snapshot = SessionSnapshot {
                            session_id: state.session_id.clone(),
                            messages: state.messages.clone(),
                            version: 0,
                            updated_at_ms: 0,
                        };
                        if let Err(e) = rt.state.save_session(&snapshot) {
                            return fail(rt, state, e);
                        }
                    }
                    rt.state.save(state)?;
                    rt.todos.cleanup(&state.run_id);
                    hooks_after_run(rt, &ctx, state);
                    rt.bus.publish(Event::RunFinished { run_id: state.run_id.clone(), answer: msg.content });
                    return Ok(());
                }
                state.pending_calls = msg.tool_calls;
                state.cursor = Cursor::RunTools { next: 0 };
                rt.state.save(state)?;
            }

            Cursor::RunTools { next } => {
                if next >= state.pending_calls.len() {
                    state.pending_calls.clear();
                    state.cursor = Cursor::AwaitModel;
                    rt.state.save(state)?;
                    continue;
                }
                match run_tool_batch(rt, state, budget, next) {
                    Batch::Done { results, executed } => {
                        append_results(rt, state, results);
                        let next_idx = next + executed;
                        // 批次已完成全部 pending_calls 时直接切回 AwaitModel 并单次存检查点，
                        // 消除旧实现“存 RunTools{len} → 下一循环立刻存 AwaitModel”的双写放大。
                        if next_idx >= state.pending_calls.len() {
                            state.pending_calls.clear();
                            state.cursor = Cursor::AwaitModel;
                        } else {
                            state.cursor = Cursor::RunTools { next: next_idx };
                        }
                        state.todos = rt.todos.get(&state.run_id);
                        rt.state.save(state)?;
                    }
                    Batch::Suspended { results, executed, reason, call_id, tool } => {
                        append_results(rt, state, results);
                        // 游标指向被挂起的调用，恢复后从它继续。
                        state.cursor = Cursor::RunTools { next: next + executed };
                        state.status = RunStatus::Suspended;
                        rt.metrics.runs_suspended.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        for hook in &rt.hooks {
                            hook.on_suspend(&ctx_of(state), &reason);
                        }
                        state.suspended = Some(Suspension { reason: reason.clone(), call_id, tool, nonce: new_id("n") });
                        state.todos = rt.todos.get(&state.run_id);
                        rt.state.save(state)?;
                        rt.bus.publish(Event::RunSuspended { run_id: state.run_id.clone(), reason });
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// 结果按调用顺序写回。超过 `limits.result_ref_bytes` 的大结果溢盘为引用：
/// 历史里只留摘要，模型经内置 `read_reference` 工具按需读取。
fn append_results(rt: &Runtime, state: &mut RunState, results: Vec<(String, ToolResult)>) {
    for (call_id, result) in results {
        if state.approved_call.as_deref() == Some(call_id.as_str()) {
            state.approved_call = None;
        }
        let result = maybe_spill(rt, result);
        state.messages.push(Message::tool_result_parts(&call_id, &result.content, result.parts));
    }
}

fn maybe_spill(rt: &Runtime, result: ToolResult) -> ToolResult {
    let cap = rt.limits.result_ref_bytes as usize;
    if cap == 0 || result.content.len() <= cap {
        return result;
    }
    match rt.blobs.spill(&result.content) {
        Ok(reference) => ToolResult {
            content: crate::engine::blobs::summary_text(&reference),
            is_error: result.is_error,
            reference: Some(reference),
            parts: result.parts,
        },
        Err(e) => {
            crate::elog!("[blobs] spill failed ({}); keeping inline", e);
            result
        }
    }
}

/// 一次批次执行的结果。
enum Batch {
    Done { results: Vec<(String, ToolResult)>, executed: usize },
    Suspended { results: Vec<(String, ToolResult)>, executed: usize, reason: String, call_id: String, tool: String },
}

enum Prepared {
    Run { tool: Arc<dyn Tool> },
    Ready(ToolResult),
    Delegate,
    Suspend { reason: String },
}

enum Exec {
    Tool(Arc<dyn Tool>),
    Delegate,
}

/// 本地工具的硬超时：`ToolSpec.timeout_ms` 对远程工具本就由引擎强制（断开等待），
/// 这里让本地实现（含 MCP stdio 工具）也受同一约束——否则一个阻塞的工具调用
/// 会让整棵运行树永久挂起，`run_timeout_ms` 只能在下一个步骤边界才检查到。
///
/// 实现：独立线程执行 invoke，父线程 `recv_timeout` 等待。同步 trait 没有抢占式取消，
/// 超时后卡死的线程被放弃（channel 断开、线程随进程退出回收），换取 run 继续推进。
/// `timeout_ms == 0` 仍表示不限时。
fn invoke_with_timeout(tool: &Arc<dyn Tool>, ctx: &CallCtx, args: &Value) -> ToolResult {
    let spec = tool.spec();
    if spec.timeout_ms == 0 || tool.manages_timeout() {
        return tool.invoke(ctx, args).unwrap_or_else(|e| ToolResult::error(e.to_string()));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let tool = tool.clone();
    let ctx = ctx.clone();
    let args = args.clone();
    let name = spec.name.clone();
    std::thread::spawn(move || {
        let _ = tx.send(tool.invoke(&ctx, &args).unwrap_or_else(|e| ToolResult::error(e.to_string())));
    });
    match rx.recv_timeout(Duration::from_millis(spec.timeout_ms)) {
        Ok(result) => result,
        Err(_) => ToolResult::error(format!(
            "tool '{}' timed out after {} ms (spec.timeout_ms)",
            name, spec.timeout_ms
        )),
    }
}

fn precheck(rt: &Runtime, state: &RunState, call: &ToolCall, ctx: &CallCtx) -> Prepared {
    let profile = match rt.profile(&state.profile) {
        Ok(p) => p,
        Err(e) => return Prepared::Ready(ToolResult::error(e.to_string())),
    };
    if !guard::tool_allowed(&profile, &call.name) {
        return Prepared::Ready(ToolResult::error(format!(
            "tool '{}' is not available in profile '{}'", call.name, state.profile
        )));
    }
    if let Err(e) = crate::engine::guardrails::check_all(
        &rt.guardrails,
        ctx,
        GuardrailStage::ToolArgs,
        &json!({ "tool": call.name, "arguments": call.arguments }),
    ) {
        return Prepared::Ready(ToolResult::error(e.to_string()));
    }
    if call.name == DELEGATE {
        return Prepared::Delegate;
    }
    let Some(tool) = rt.tools.get(&call.name) else {
        return Prepared::Ready(ToolResult::error(format!("unknown tool: {}", call.name)));
    };
    let spec = tool.spec();
    // 参数校验先于权限裁决：非法参数是模型错误，不执行也没有副作用；
    // 返回模型可读的错误（带 schema 预览）让它下一轮自我修正。
    if let Err(msg) = crate::engine::schema::validate(&spec.parameters, &call.arguments) {
        return Prepared::Ready(ToolResult::error(format!(
            "invalid arguments for tool '{}': {}; expected schema: {}",
            call.name,
            msg,
            crate::engine::preview(&spec.parameters.to_string(), 300)
        )));
    }
    let approved = state.approved_call.as_deref() == Some(call.id.as_str());
    match guard::authorize(rt.policy.as_ref(), ctx, &spec, &call.arguments, approved) {
        Verdict::Run => {}
        Verdict::Deny(reason) => return Prepared::Ready(ToolResult::error(format!("denied: {reason}"))),
        Verdict::Ask(reason) => {
            if state.depth > 0 {
                return Prepared::Ready(ToolResult::error("denied: child runs cannot wait for approval"));
            }
            let req = ApprovalRequest { run_id: state.run_id.clone(), tool: call.name.clone(), reason: reason.clone() };
            match rt.frontend.approve(&req) {
                Approval::Granted => {}
                Approval::Denied => return Prepared::Ready(ToolResult::error(format!("not approved: {reason}"))),
                Approval::Pending => return Prepared::Suspend { reason },
            }
        }
    }
    for hook in &rt.hooks {
        if let Err(e) = hook.before_tool(ctx, call) {
            return Prepared::Ready(ToolResult::error(format!("blocked by hook '{}': {e}", hook.name())));
        }
    }
    Prepared::Run { tool }
}

fn publish_llm_delta(
    bus: &crate::engine::events::EventBus,
    run_id: &str,
    step: u32,
    delta: LlmDelta,
) {
    let event = match delta {
        LlmDelta::Text(text) => Event::LlmDelta {
            run_id: run_id.to_string(),
            step,
            text,
            tool_call: None,
            reasoning: None,
        },
        LlmDelta::Reasoning(reasoning) => Event::LlmDelta {
            run_id: run_id.to_string(),
            step,
            text: String::new(),
            tool_call: None,
            reasoning: Some(reasoning),
        },
        LlmDelta::ToolCall(tool_call) => Event::LlmDelta {
            run_id: run_id.to_string(),
            step,
            text: String::new(),
            tool_call: Some(tool_call),
            reasoning: None,
        },
    };
    bus.publish(event);
}

fn finish_call(rt: &Runtime, ctx: &CallCtx, call: &ToolCall, result: &mut ToolResult, duration_ms: u64) {
    if let Err(e) = crate::engine::guardrails::check_all(
        &rt.guardrails,
        ctx,
        GuardrailStage::ToolResult,
        &json!({ "tool": call.name, "content": result.content, "is_error": result.is_error }),
    ) {
        *result = ToolResult::error(format!("blocked by guardrail: {e}"));
    }
    rt.metrics.tool_calls_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if result.is_error {
        rt.metrics.tool_errors_total.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    for hook in &rt.hooks {
        hook.after_tool(ctx, call, result);
    }
    rt.trace(ctx, "tool", &format!("{} is_error={}", call.name, result.is_error));
    rt.bus.publish(Event::ToolFinished {
        run_id: ctx.run_id.clone(),
        name: call.name.clone(),
        call_id: call.id.clone(),
        is_error: result.is_error,
        duration_ms,
        result_preview: crate::engine::preview(&result.content, 200),
    });
}

fn flush_parallel(
    rt: &Runtime,
    state: &RunState,
    budget: &Budget,
    batch: &mut Vec<(ToolCall, CallCtx, Exec)>,
    results: &mut Vec<(String, ToolResult)>,
) {
    if batch.is_empty() { return; }
    let execute = |call: &ToolCall, ctx: &CallCtx, exec: &Exec| -> (ToolResult, u64) {
        let started = Instant::now();
        let result = match exec {
            Exec::Tool(tool) => invoke_with_timeout(tool, ctx, &call.arguments),
            Exec::Delegate => delegate(rt, state, budget, call),
        };
        (result, started.elapsed().as_millis() as u64)
    };
    if batch.len() == 1 {
        let (call, ctx, exec) = batch.remove(0);
        let (mut result, duration_ms) = execute(&call, &ctx, &exec);
        finish_call(rt, &ctx, &call, &mut result, duration_ms);
        results.push((call.id, result));
        return;
    }
    let mut outs: Vec<(ToolResult, u64)> = Vec::with_capacity(batch.len());
    std::thread::scope(|s| {
        let handles: Vec<_> = batch
            .iter()
            .map(|(call, ctx, exec)| s.spawn(move || execute(call, ctx, exec)))
            .collect();
        for h in handles {
            outs.push(h.join().unwrap_or_else(|_| (ToolResult::error("tool panicked"), 0)));
        }
    });
    for ((call, ctx, _), (mut result, duration_ms)) in batch.drain(..).zip(outs) {
        finish_call(rt, &ctx, &call, &mut result, duration_ms);
        results.push((call.id, result));
    }
}

fn run_tool_batch(rt: &Runtime, state: &RunState, budget: &Budget, start: usize) -> Batch {
    let mut results: Vec<(String, ToolResult)> = vec![];
    let mut batch: Vec<(ToolCall, CallCtx, Exec)> = vec![];
    let mut suspend: Option<(String, String, String)> = None;
    let parallel_cap = rt.limits.parallel_tools.max(1) as usize;

    let mut i = start;
    while i < state.pending_calls.len() {
        let call = state.pending_calls[i].clone();
        let mut ctx = ctx_of(state);
        ctx.call_id = call.id.clone();
        match precheck(rt, state, &call, &ctx) {
            Prepared::Suspend { reason } => {
                suspend = Some((reason, call.id.clone(), call.name.clone()));
            }
            Prepared::Delegate => {
                rt.bus.publish(Event::ToolStarted {
                    run_id: state.run_id.clone(),
                    name: call.name.clone(),
                    call_id: call.id.clone(),
                    args_preview: crate::engine::preview(&call.arguments.to_string(), 200),
                });
                if parallel_cap > 1 && batch.len() < parallel_cap {
                    batch.push((call, ctx, Exec::Delegate));
                } else {
                    flush_parallel(rt, state, budget, &mut batch, &mut results);
                    let started = Instant::now();
                    let mut result = delegate(rt, state, budget, &call);
                    finish_call(rt, &ctx, &call, &mut result, started.elapsed().as_millis() as u64);
                    results.push((call.id.clone(), result));
                }
            }
            Prepared::Ready(result) => {
                // 未执行也要成对发事件：权限拒绝/参数非法/未知工具同样是"模型发起的工具调用"，
                // 缺了 ToolFinished 会让 metrics/回放漏掉这些调用。
                flush_parallel(rt, state, budget, &mut batch, &mut results);
                rt.bus.publish(Event::ToolStarted {
                    run_id: state.run_id.clone(),
                    name: call.name.clone(),
                    call_id: call.id.clone(),
                    args_preview: crate::engine::preview(&call.arguments.to_string(), 200),
                });
                let mut result = result;
                finish_call(rt, &ctx, &call, &mut result, 0);
                results.push((call.id.clone(), result));
            }
            Prepared::Run { tool } => {
                rt.bus.publish(Event::ToolStarted {
                    run_id: state.run_id.clone(),
                    name: call.name.clone(),
                    call_id: call.id.clone(),
                    args_preview: crate::engine::preview(&call.arguments.to_string(), 200),
                });
                let parallelizable = tool.spec().side_effect == SideEffect::Read && parallel_cap > 1 && batch.len() < parallel_cap;
                if parallelizable {
                    batch.push((call, ctx, Exec::Tool(tool)));
                } else {
                    flush_parallel(rt, state, budget, &mut batch, &mut results);
                    let started = Instant::now();
                    let mut result = invoke_with_timeout(&tool, &ctx, &call.arguments);
                    finish_call(rt, &ctx, &call, &mut result, started.elapsed().as_millis() as u64);
                    results.push((call.id.clone(), result));
                }
            }
        }
        if suspend.is_some() { break; }
        i += 1;
    }
    flush_parallel(rt, state, budget, &mut batch, &mut results);
    let executed = i - start;
    match suspend {
        Some((reason, call_id, tool)) => Batch::Suspended { results, executed, reason, call_id, tool },
        None => Batch::Done { results, executed },
    }
}

/// 子运行：独立上下文、独立 profile、预算从整棵运行树里扣、深度有上限，只把最终答案还给父运行。
fn delegate(rt: &Runtime, state: &RunState, budget: &Budget, call: &ToolCall) -> ToolResult {
    let arg = |k: &str| call.arguments.get(k).and_then(Value::as_str).map(String::from);
    let (Some(profile), Some(input)) = (arg("profile"), arg("input")) else {
        return ToolResult::error("delegate requires string arguments 'profile' and 'input'");
    };
    if state.depth + 1 > rt.limits.max_depth {
        return ToolResult::error(format!("max delegation depth ({}) reached", rt.limits.max_depth));
    }
    if let Err(e) = rt.profile(&profile) {
        return ToolResult::error(e.to_string());
    }
    // 可选验证：verify {profile, expect} —— 子运行完成后由验证子运行按 PASS 协议复核。
    // fail-fast：参数形状/profile 存在性在启动子运行前校验。
    let (v_profile, v_expect) = match call.arguments.get("verify") {
        Some(Value::Object(o)) => (
            o.get("profile").and_then(Value::as_str).map(String::from),
            o.get("expect").and_then(Value::as_str).map(String::from),
        ),
        Some(_) => return ToolResult::error("verify must be an object with string 'profile' and 'expect'"),
        None => (None, None),
    };
    if call.arguments.get("verify").is_some() && (v_profile.is_none() || v_expect.is_none()) {
        return ToolResult::error("verify requires string arguments 'profile' and 'expect'");
    }
    if let Some(vp) = &v_profile {
        if let Err(e) = rt.profile(vp) {
            return ToolResult::error(format!("verify profile unknown: {e}"));
        }
    }
    // 异步委派：子运行在独立线程驱动（同一棵预算树），立即返回 handle；
    // 结果经 delegate_result 工具轮询。尽力而为——进程退出时未完成的子运行被放弃。
        // 注意:arg() 只取字符串参数;async 是布尔值,单独读取。
    let is_async = call.arguments.get("async").and_then(Value::as_bool).unwrap_or(false);
    if is_async {
        // start_handle 返回与注册表条目**同一个**取消标记 Arc——
        // delegate_result {cancel} 置位的就是子运行 Budget 监听的那一个（历史缺陷：两个不同 Arc）。
        // 异步子运行获得**独立**预算（授予额 = min(父剩余, profile.max_steps)），
        // 父可经 budget_grant 从自己剩余中追加——总上限不被突破，取消标记仍沿树传播。
        let granted = budget
            .remaining_steps()
            .min(rt.profile(&profile).map(|p| p.max_steps).unwrap_or(rt.limits.total_steps));
        let budget2 = Arc::new(budget.fork_detached(granted));
        let (handle, cancel_flag) = rt.async_delegates.start_handle(&profile, &state.session_id, budget2.clone(), &state.run_id);
        // own 取消标记叠加到 fork 预算（fork 已复制父 cancels——嵌套传播保持）
        budget2.add_cancel(cancel_flag.clone());
        let child_run_id2 = crate::engine::state::new_id("r");
        rt.async_delegates.set_child_run_id(&handle, &child_run_id2);
        ASYNC_RUNNING.fetch_add(1, Ordering::SeqCst);
        let rt2 = rt.clone();
        let profile2 = profile.clone();
        let input2 = input.clone();
        let handle2 = handle.clone();
        let v_profile2 = v_profile.clone();
        let v_expect2 = v_expect.clone();
        let parent_id = state.run_id.clone();
        let state_session = state.session_id.clone();
        let parent_depth = state.depth;
        let parent_roles = state.roles.clone();
        // 线程体：与同步 delegate 完全同语义（会话共享、角色沿树传播、深度计入父链）。
        let body = move || {
            let _running = AsyncRunningGuard; // panic-safe:正常/panic 都递减
            // 与同步 delegate 完全同语义:会话共享(黑板/草稿区跨父子)、角色沿树传播、
            // 深度计入父链(max_depth 对异步链同样生效)。
            let req = RunRequest {
                input: input2,
                profile: Some(profile2.clone()),
                session_id: Some(state_session.clone()),
                roles: vec![],
                parent: Some(Parent {
                    run_id: parent_id,
                    depth: parent_depth + 1,
                    budget: (*budget2).clone(),
                    roles: parent_roles,
                }),
                continue_session: false,
            };
            match start_with_run_id(&rt2, req, child_run_id2.clone()) {
                Ok(c) if c.status == RunStatus::Finished => {
                    // 可选验证：验证子运行是子运行的子运行（消耗子自己的预算——
                    // 验证成本计入委派授予额，父预算不受影响）。
                    let answer = c.answer.clone().unwrap_or_default();
                    let answer = match (&v_profile2, &v_expect2) {
                        (Some(vp), Some(ve)) => {
                            match run_verifier(&rt2, &c.run_id, c.depth, &budget2, &c.session_id, &c.roles, vp, ve, &answer) {
                                Ok((passed, verdict)) => {
                                    format!("{answer}\n\n{}", verification_note(passed, vp, &verdict))
                                }
                                Err(e) => format!("{answer}\n\n[verification unavailable: {e}]"),
                            }
                        }
                        _ => answer,
                    };
                    rt2.async_delegates.finish(&handle2, Some(c.run_id), Some(answer), None);
                }
                Ok(c) => {
                    rt2.async_delegates.finish(&handle2, Some(c.run_id), None, Some(format!("child ended in status {:?}", c.status)));
                }
                Err(e) => {
                    rt2.async_delegates.finish(&handle2, Some(child_run_id2), None, Some(e.to_string()));
                }
            }
        };
        // Builder::spawn 而非 thread::spawn：线程创建失败（资源耗尽）时回退——
        // 计数回退 + 条目标记 failed + 返回错误结果，而不是 panic 把父运行炸掉。
        // take_forced_spawn_failure 是 debug-only 测试钩子（release 恒 false）。
        // JoinHandle 立即丢弃（detached），与旧实现一致。
        let spawned: std::io::Result<()> = if take_forced_spawn_failure() {
            Err(std::io::Error::new(std::io::ErrorKind::ResourceBusy, "simulated spawn failure (test hook)"))
        } else {
            std::thread::Builder::new()
                .name(format!("async-delegate-{handle}"))
                .spawn(body)
                .map(|_| ())
        };
        if let Err(e) = spawned {
            // spawn 失败没有线程体,RAII guard 不会兜底——必须在这里回退计数,
            // 否则 draining 会白等满 30 秒 grace。
            ASYNC_RUNNING.fetch_sub(1, Ordering::SeqCst);
            rt.async_delegates.finish(&handle, None, None, Some(format!("thread spawn failed: {e}")));
            return ToolResult::error(format!("async delegate '{handle}' could not start: thread spawn failed ({e})"));
        }
        rt.bus.publish(Event::DelegateStarted {
            run_id: state.run_id.clone(),
            handle: handle.clone(),
            profile: profile.clone(),
        });
        return ToolResult::ok(format!(
            "async delegate started: handle={handle} profile={profile}; poll with delegate_result {{\"handle\":\"{handle}\"}}"
        ));
    }
    let child = start(
        rt,
        RunRequest {
            input,
            profile: Some(profile),
            session_id: Some(state.session_id.clone()),
            roles: vec![],
            parent: Some(Parent { run_id: state.run_id.clone(), depth: state.depth + 1, budget: budget.clone(), roles: state.roles.clone() }),
            continue_session: false,
        },
    );
    match child {
        Ok(c) if c.status == RunStatus::Finished => {
            let answer = c.answer.unwrap_or_default();
            match (&v_profile, &v_expect) {
                (Some(vp), Some(ve)) => {
                    match run_verifier(rt, &state.run_id, state.depth, budget, &state.session_id, &state.roles, vp, ve, &answer) {
                        Ok((passed, verdict)) => {
                            let note = verification_note(passed, vp, &verdict);
                            ToolResult::ok(format!("{answer}\n\n{note}"))
                        }
                        Err(e) => ToolResult::ok(format!("{answer}\n\n[verification unavailable: {e}]")),
                    }
                }
                _ => ToolResult::ok(answer),
            }
        }
        Ok(c) => ToolResult::error(format!("child run ended in status {:?}", c.status)),
        Err(e) => ToolResult::error(format!("child run failed: {e}")),
    }
}

/// 按 profile.pricing 计算一次调用的成本（微美元）；未配置计价表返回 0。
fn usage_cost_micros(
    usage: &Usage,
    pricing: Option<&crate::engine::registry::manifest::ModelPricing>,
) -> u64 {
    let Some(pricing) = pricing else { return 0 };
    let cached = usage.cached_tokens.min(usage.prompt_tokens);
    let billable_input = usage.prompt_tokens.saturating_sub(cached);
    let cost = (billable_input as f64 / 1000.0) * pricing.input_per_1k
        + (cached as f64 / 1000.0) * pricing.cached_input_per_1k
        + (usage.completion_tokens as f64 / 1000.0) * pricing.output_per_1k;
    (cost * 1_000_000.0).round().max(0.0) as u64
}

/// 生成 <agent_status> 块（§2.6 Agent 状态栏）。
fn status_block(rt: &Runtime, state: &RunState) -> String {
    let profile = rt.profile(&state.profile).unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let secs = now % 60;
    let mins = (now / 60) % 60;
    let hours = (now / 3600) % 24;
    let days = now / 86400;
    let mut tool_counts: std::collections::BTreeMap<String, u32> = Default::default();
    for m in &state.messages {
        for tc in &m.tool_calls {
            *tool_counts.entry(tc.name.clone()).or_insert(0) += 1;
        }
    }
    let tool_lines: Vec<String> = tool_counts.iter().map(|(name, count)| format!("  {name}: {count} calls")).collect();
    let steps_left = profile.max_steps.saturating_sub(state.steps);
    format!(
        "<agent_status>\nsteps: {}/{} ({} remaining)\nrun_id: {}\nprofile: {}\ndepth: {}\nrevisions: {}\n\ntools_called:\n{}\n\ncurrent_time: day {days}, {hours:02}:{mins:02}:{secs:02} UTC\n</agent_status>",
        state.steps, profile.max_steps, steps_left, state.run_id, state.profile, state.depth, state.revisions,
        if tool_lines.is_empty() { "  (none yet)".to_string() } else { tool_lines.join("\n") },
    )
}

/// Skills 目录注入(启动时缓存于 Runtime,组装时零 IO)。
fn skill_catalog(rt: &Runtime) -> Option<String> {
    rt.skills_catalog.clone()
}

/// 顺序执行 hooks 的 before_llm:返回改写后的请求(多 hook 后者覆盖前者)。
/// 原地版 before_llm:hook 链按序改写同一份请求(后者覆盖前者)。
/// 无 hook 时零拷贝(返回原借用)——热路径优化。
fn hooks_before_llm_mut(rt: &Runtime, ctx: &CallCtx, req: &mut LlmRequest) {
    if rt.hooks.is_empty() {
        return;  // 最常见路径:零开销
    }
    for hook in &rt.hooks {
        match hook.before_llm(ctx, req) {
            Ok(Some(rewritten)) => *req = rewritten,
            Ok(None) => {}
            Err(_) => {}  // fail-open:hook 故障不阻断(观测扩展语义)
        }
    }
}

fn hooks_after_llm(rt: &Runtime, ctx: &CallCtx, req: &LlmRequest, resp: &LlmResponse) {
    for hook in &rt.hooks {
        hook.after_llm(ctx, req, resp);
    }
}

fn hooks_before_run(rt: &Runtime, ctx: &CallCtx, input: &str) -> Result<()> {
    for hook in &rt.hooks {
        if let Err(e) = hook.before_run(ctx, input) {
            return Err(AgentError::Stopped(format!("blocked by hook '{}': {e}", hook.name())));
        }
    }
    Ok(())
}

fn hooks_after_run(rt: &Runtime, ctx: &CallCtx, state: &RunState) {
    for hook in &rt.hooks {
        hook.after_run(ctx, state);
    }
}

fn hooks_on_context(rt: &Runtime, ctx: &CallCtx, req: &mut LlmRequest) -> Result<()> {
    for hook in &rt.hooks {
        hook.on_context(ctx, req)?;
    }
    Ok(())
}

fn hooks_on_memory_write(rt: &Runtime, ctx: &CallCtx, source: crate::contracts::MemorySource, key: &str, value: &str) -> Result<()> {
    for hook in &rt.hooks {
        hook.on_memory_write(ctx, source, key, value)?;
    }
    Ok(())
}

fn hooks_on_memory_read(rt: &Runtime, ctx: &CallCtx, query: &str, results: &mut Vec<String>) {
    for hook in &rt.hooks {
        hook.on_memory_read(ctx, query, results);
    }
}

#[cfg(test)]
mod delegate_registry_tests {
    use super::*;

    /// finish 的取消判定：flag 置位 → cancelled；嵌套祖先取消（错误消息为 Budget
    /// 的固定文案）→ cancelled；普通失败 → failed；取消请求后抢先跑完 → finished。
    #[test]
    fn finish_classifies_cancelled_failed_finished() {
        let reg = AsyncDelegateRegistry::default();

        // ① 本 handle 被请求取消 + 错误收场 → cancelled
        let (h1, _) = reg.start_handle("p", "s-test", Arc::new(Budget::new(16, 0)), "parent-r");
        assert!(reg.request_cancel(&h1), "running 条目应可取消");
        reg.finish(&h1, None, None, Some("run cancelled by parent".into()));
        assert_eq!(reg.get(&h1).unwrap().status, "cancelled");

        // ② 未请求取消 + 普通错误 → failed（旧实现按"错误含 cancelled"判,会把
        //    恰好含该词的失败误标;现在只认 flag 或 Budget 固定文案）
        let (h2, _) = reg.start_handle("p", "s-test", Arc::new(Budget::new(16, 0)), "parent-r");
        reg.finish(&h2, None, None, Some("upstream reported: operation cancelled by remote".into()));
        assert_eq!(reg.get(&h2).unwrap().status, "failed");

        // ③ 嵌套异步:祖先 handle 被取消,本条目 flag 未置位,但错误是 Budget 取消文案 → cancelled；
        //    Err 路径现在也带预生成的 child_run_id（取消场景可按子 run 回放）
        let (h3, _) = reg.start_handle("p", "s-test", Arc::new(Budget::new(16, 0)), "parent-r");
        reg.finish(&h3, Some("r-9".to_string()), None, Some("run cancelled by parent".into()));
        let e3 = reg.get(&h3).unwrap();
        assert_eq!(e3.status, "cancelled");
        assert_eq!(e3.child_run_id.as_deref(), Some("r-9"), "取消条目应记录 child_run_id");

        // ④ 取消请求后子运行抢先跑完（竞争窗口）→ finished,错误为空
        let (h4, _) = reg.start_handle("p", "s-test", Arc::new(Budget::new(16, 0)), "parent-r");
        assert!(reg.request_cancel(&h4));
        reg.finish(&h4, Some("r-1".into()), Some("answer".into()), None);
        let e4 = reg.get(&h4).unwrap();
        assert_eq!(e4.status, "finished");
        assert_eq!(e4.answer.as_deref(), Some("answer"));
    }
}
