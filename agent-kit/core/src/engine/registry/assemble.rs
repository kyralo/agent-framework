//! 装配：按 manifest 把每个槽位接上"内置实例"或"经管线转发的扩展实现"。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::manifest::{Fallback, Limits, Manifest, Profile};
use crate::contracts::*;
use crate::defaults::*;
use crate::engine::blobs::{BlobStore, ReadReferenceTool};
use crate::engine::events::EventBus;
use crate::engine::remote::{
    RemoteContextAssembler, RemoteEvaluator, RemoteGuardrail, RemoteHook, RemoteLlm,
    RemoteMemoryStore, RemotePermission, RemotePlanner, RemoteSandbox, RemoteStateStore, RemoteTool,
    RemoteTracer,
};
use crate::engine::run_loop::{self, RunRequest};
use crate::engine::state::StateManager;
use crate::engine::team_notes::{TeamNoteRead, TeamNoteWrite};
use crate::engine::coding::{CodeSearch, GitCommit, GitDiff, GitStatus};
use crate::engine::files::{FileEditTool, FileReadTool, FileWriteTool};
use crate::engine::memory::{HybridMemoryStore, MemoryReadTool, MemoryWriteTool, SlotMemoryReadTool, SlotMemoryWriteTool};
use crate::engine::skills::{SkillLoadTool, SkillRegistry};
use crate::engine::retrieval::{RetrievalAddTool, RetrievalSearchTool, RetrievalStore};
use crate::engine::todos::{TodoBoard, TodoWriteTool};
use crate::engine::tool_registry::ToolRegistry;
use crate::engine::transport::{PipelineServer, PluginConn};
use crate::error::{AgentError, Result};

/// 装配好的运行时：引擎自己持有的部分（事件总线、状态、限制、profiles）加上各槽位的实现。
///
/// `Clone` 供异步 delegate：子运行在独立线程驱动一份 Arc 共享的运行时快照
/// （预算/总线/工具/槽位实例全部 Arc 共享，克隆只是引用计数）。
#[derive(Clone)]
pub struct Runtime {
    pub bus: Arc<EventBus>,
    pub state: Arc<StateManager>,
    pub limits: Limits,
    pub profiles: BTreeMap<String, Profile>,
    pub llm: Arc<dyn LlmProvider>,
    /// 命名模型（llm 槽位带 `model` 标签的扩展）：profile.llm 按名路由。
    pub llm_models: std::collections::BTreeMap<String, Arc<dyn LlmProvider>>,
    /// 内置 echo 模型：`profile.llm = "builtin"` 显式选它（与配置文档承诺一致）——
    /// 不走 llm_for 的"缺键回退主模型"兜底路径。
    pub builtin_llm: Arc<dyn LlmProvider>,
    /// 异步 delegate 注册表：handle -> 状态/答案（条目持久化，重启可恢复中断子运行）。
    pub async_delegates: Arc<crate::engine::run_loop::AsyncDelegateRegistry>,
    /// 运行注册表：全部活跃运行（含挂起）可列举/按 run_id 寻址（agent.list_runs）。
    pub run_registry: Arc<crate::engine::run_loop::RunRegistry>,
    /// 团队黑板（广播 + 私有收件箱）：工具与 run_loop 的收件箱自动投递共享同一实例。
    pub team_notes: Arc<crate::engine::team_notes::TeamNotes>,
    pub tools: ToolRegistry,
    pub context: Arc<dyn ContextAssembler>,
    /// 大结果的溢盘存储；`read_reference` 内置工具从这里读。
    pub blobs: Arc<BlobStore>,
    /// 规划的待办板；`todo_write` 内置工具从这里读写。
    pub todos: Arc<TodoBoard>,
    /// Prometheus 指标（runs/llm/tool/event 计数）。
    pub metrics: Arc<crate::engine::metrics::Metrics>,
    /// 用户记忆存储(AGENT_KIT_MEMORY=on 时非空):经验沉淀/检索共用同一套存储。
    pub memory_store: Option<Arc<crate::engine::memory::HybridMemoryStore>>,
    /// Skills 目录(启动时扫描一次缓存——每次组装重复扫目录是纯 IO 浪费)。
    pub skills_catalog: Option<String>,
    /// 任务感知组装视图(layered 等;组装时带任务目标——上下文感知压缩的输入)。
    pub task_context: Option<Arc<dyn crate::contracts::TaskAwareAssembler>>,
    pub memory: Option<Arc<dyn MemoryStore>>,
    pub planner: Option<Arc<dyn Planner>>,
    pub sandbox: Option<Arc<dyn Sandbox>>,
    pub policy: Arc<dyn PermissionPolicy>,
    pub tracer: Option<Arc<dyn Tracer>>,
    pub hooks: Vec<Arc<dyn Hook>>,
    /// 内容策略（fail-closed、并行检查）；空链零开销。
    pub guardrails: Vec<Arc<dyn Guardrail>>,
    pub evaluator: Option<Arc<dyn Evaluator>>,
    pub frontend: Arc<dyn Frontend>,
}

/// 取已连接且在该槽位上被接受的插件。
fn connected(pipeline: Option<&PipelineServer>, plugin: &str, slot: &str) -> Option<Arc<PluginConn>> {
    pipeline?.plugin(plugin).filter(|c| c.slots.iter().any(|s| s.slot == slot))
}

fn missing(plugin: &str, slot: &str, required: bool, fallback: Fallback) -> Result<()> {
    if required || fallback == Fallback::Fail {
        return Err(AgentError::Pipeline(format!("plugin '{plugin}' is not connected for slot '{slot}'")));
    }
    crate::elog!("[registry] plugin '{}' not connected for '{}', using builtin", plugin, slot);
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// journal 健康守卫（纯函数，便于单测）：只要发生过写失败就保守停用 GC 删除，
/// **直到基座重启**——失败窗口内保存的引用没有 journal 行，自愈式解除会把它们
/// 暴露给下一轮回收（数据丢失风险）；宁可存储增长（有告警），绝不误删。
/// 重启后恢复回收（活跃 run 的引用随检查点重新续期）。
fn gc_blocked_by_journal_errors(errors: u64) -> bool {
    errors > 0
}

/// 一轮 blob GC：journal + TTL 判定保留集合，删除其余文件；随后修剪窗口外的
/// journal 行（其文件已删，防止日志库无限膨胀）。
/// **空日志保护**：journal 读不到或为空 → 返回 0（不删任何文件）——
/// 引用日志缺失时无法区分"确实无溢盘"与"日志库被误删"，宁可保守。
/// **写失败守卫**：journal 曾写失败（见 [`gc_blocked_by_journal_errors`]）→ 同样跳过删除。
pub(crate) fn blob_gc_pass(blobs: &BlobStore, sql: &SqliteStateStore, ttl_ms: i64) -> usize {
    let Ok(journal) = sql.blob_journal() else { return 0 };
    if journal.is_empty() {
        return 0;
    }
    let now = now_ms();
    let (errors, _first_error_ms) = sql.journal_health();
    if gc_blocked_by_journal_errors(errors) {
        crate::elog!("[blobs] WARNING: journal 曾写失败（{errors} 次）——GC 停用删除直到基座重启（失败窗口内保存的引用没有日志行，误删风险）");
        return 0;
    }
    let kept: std::collections::BTreeSet<String> = journal
        .into_iter()
        .filter(|(_, last_seen)| now.saturating_sub(*last_seen) <= ttl_ms)
        .map(|(id, _)| id)
        .collect();
    let removed = blobs.cleanup_orphans(&kept).unwrap_or(0);
    match sql.prune_blob_refs(now.saturating_sub(ttl_ms)) {
        Ok(n) if n > 0 => crate::elog!("[blobs] GC pruned {n} stale journal row(s)"),
        _ => {}
    }
    removed
}

impl Runtime {
    pub fn build(manifest: &Manifest, pipeline: Option<&PipelineServer>, frontend: Arc<dyn Frontend>) -> Result<Runtime> {
        manifest.validate()?;
        let on = |slot: &str| manifest.resolve(slot).enabled;
        let builtin = |slot: &str| manifest.resolve(slot).builtin;

        let bus = Arc::new(EventBus::new());
        frontend.attach(bus.as_ref());

        // llm：单实现槽位，replace;支持降级链(fallback_to 引用的插件按序经管线降级)。
        let builtin_llm: Arc<dyn LlmProvider> = Arc::new(EchoLlm);
        let mut llm = builtin_llm.clone();
        if let Some(ext) = manifest.resolve("llm").extensions.first() {
            match connected(pipeline, &ext.plugin, "llm") {
                Some(conn) => {
                    let timeout = Duration::from_millis(manifest.limits.llm_timeout_ms.max(1));
                    // 降级链:fallback_to 插件的 RemoteLlm 依次进链;fallback=builtin 时链尾追加内置。
                    let mut chain: Vec<Arc<dyn LlmProvider>> = Vec::new();
                    for fb_name in &ext.fallback_to {
                        if let Some(fb_conn) = connected(pipeline, fb_name, "llm") {
                            chain.push(Arc::new(RemoteLlm::with_retries(fb_conn, None, timeout, manifest.limits.llm_retries)));
                        }
                    }
                    if ext.fallback == Fallback::Builtin {
                        chain.push(builtin_llm.clone());
                    }
                    llm = Arc::new(RemoteLlm::with_chain(conn, chain, timeout, manifest.limits.llm_retries));
                }
                None => missing(&ext.plugin, "llm", ext.required, ext.fallback)?,
            }
        }

        // 命名模型（llm 槽位带 model 标签的扩展）：profile.llm 按名路由，每模型独立超时/重试/降级。
        let mut llm_models: std::collections::BTreeMap<String, Arc<dyn LlmProvider>> = std::collections::BTreeMap::new();
        for ext in manifest.resolve("llm").extensions.iter().filter(|e| e.model.is_some()) {
            let model_name = ext.model.clone().expect("checked");
            match connected(pipeline, &ext.plugin, "llm") {
                Some(conn) => {
                    let timeout = Duration::from_millis(manifest.limits.llm_timeout_ms.max(1));
                    llm_models.insert(model_name.clone(), Arc::new(RemoteLlm::with_retries(conn, None, timeout, manifest.limits.llm_retries)));
                }
                None => missing(&ext.plugin, "llm", ext.required, ext.fallback)?,
            }
        }

        // 命名模型装配校验：profile.llm 引用了已声明的模型名，但该插件是 optional
        // 且未连上时 llm_models 缺键——llm_for 会静默回退主模型，"subagent 用便宜模型"
        // 的分层失效且无告警。这里显式 WARNING 指名受影响的 profile。
        for (pname, p) in &manifest.profiles {
            if let Some(model) = &p.llm {
                if model != "builtin" && !llm_models.contains_key(model) {
                    crate::elog!(
                        "[registry] WARNING: profile '{}' references model '{}' which is not connected; runs will fall back to the primary model",
                        pname, model
                    );
                }
            }
        }

        // 工作区根（per-Runtime，随工具实例持有）：manifest [sandbox.config] workdir
        // > AGENT_KIT_WORKDIR > 进程 cwd——同一进程多 Runtime 互不影响。
        let workspace = crate::engine::files::Workspace::resolve(
            manifest.resolve("sandbox").config.as_ref().and_then(|c| c.get("workdir")).and_then(|w| w.as_str()),
        );
        if workspace.root != std::env::current_dir().unwrap_or_default() {
            crate::elog!("[registry] workspace root: {}", workspace.root.display());
        }

        // tools：多实现槽位，add。内置 clock（时钟）与 read_reference（大结果按需读取）。
        let blobs = Arc::new(BlobStore::from_env());
        let todos = Arc::new(TodoBoard::new());
        let metrics = crate::engine::metrics::shared_metrics();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(ClockTool))?;
        tools.register(Arc::new(ReadReferenceTool::new(blobs.clone())))?;
        tools.register(Arc::new(TodoWriteTool::new(todos.clone(), bus.clone())))?;

        // 文件编辑三件套（始终注册——通用 Agent 的基座工具,受 RBAC 管控）
        tools.register(Arc::new(FileReadTool { ws: workspace.clone() }))?;
        tools.register(Arc::new(FileEditTool { ws: workspace.clone() }))?;
        tools.register(Arc::new(FileWriteTool { ws: workspace.clone() }))?;

        // sandbox 扩展:管线代理(exec 转发,超时/输出上限由插件侧负责);
        // 内置 deny(默认,无 exec 工具)/local(超时 + 输出上限)。
        let ext_sandbox = manifest.resolve("sandbox").extensions.first().cloned();
        let sandbox_ext_connected = ext_sandbox.as_ref().and_then(|e| connected(pipeline, &e.plugin, "sandbox"));
        let sandbox: Option<Arc<dyn Sandbox>> = match &sandbox_ext_connected {
            Some(conn) => Some(Arc::new(RemoteSandbox::new(conn.clone()))),
            None => {
                if let Some(ext) = &ext_sandbox {
                    missing(&ext.plugin, "sandbox", ext.required, ext.fallback)?;
                }
                match (on("sandbox"), builtin("sandbox").as_str()) {
                    (false, _) => None,
                    (true, "local") => Some(Arc::new(LocalSandbox::from_env())),
                    (true, _) => Some(Arc::new(DenySandbox)),
                }
            }
        };
        // 沙箱接入执行路径：`local` 或已连接的沙箱扩展注册 run_command（唯一的命令执行入口；
        // side_effect=Dangerous 走权限管控）。deny（默认）不注册——"看不见即不可用"。
        // 覆盖面：内置文件/coding 工具不经沙箱（见 security-rbac.md）。
        if let Some(sb) = &sandbox {
            let sandbox_builtin = builtin("sandbox");
            let sandbox_label = if sandbox_ext_connected.is_some() { "plugin" } else { sandbox_builtin.as_str() };
            if sandbox_builtin == "local" || sandbox_ext_connected.is_some() {
                tools.register(Arc::new(crate::engine::exec::RunCommandTool::with_workdir(sb.clone(), &workspace)))?;
                crate::elog!(
                    "[registry] sandbox '{}': run_command + coding git commands routed via Sandbox::exec; file tools (workdir-confined) and code_search are NOT sandboxed",
                    sandbox_label
                );
            }
        }


        // Coding 工具包:git 三件套 + 代码搜索(AGENT_KIT_CODING=on 时注册)
        if std::env::var("AGENT_KIT_CODING").map(|v| v == "on" || v == "true").unwrap_or(false) {
            // coding 命令执行经沙箱:仅当功能沙箱(local/远端扩展)在位时路由 Sandbox::exec;
            // deny 或未配沙箱 → 直接执行(RBAC/审批管控)。文件三件套/code_search 不经沙箱。
            let coding_sandboxed = builtin("sandbox") == "local" || sandbox_ext_connected.is_some();
            let coding_exec = Arc::new(crate::engine::coding::CodingExec::new(
                sandbox.as_ref().filter(|_| coding_sandboxed).cloned(),
                workspace.clone(),
            ));
            tools.register(Arc::new(GitStatus::new(coding_exec.clone())))?;
            tools.register(Arc::new(GitDiff::new(coding_exec.clone())))?;
            tools.register(Arc::new(GitCommit::new(coding_exec)))?;
            tools.register(Arc::new(CodeSearch { ws: workspace.clone() }))?;
            crate::elog!(
                "[registry] coding tools registered (sandbox routing: {})",
                if coding_sandboxed { "Sandbox::exec" } else { "direct" }
            );
        }

        // Skills 渐进披露（可选，AGENT_KIT_SKILLS_DIR 指向 skills 目录，默认 "skills"；只扫描一次）
        let skills_dir = std::env::var("AGENT_KIT_SKILLS_DIR").unwrap_or_else(|_| "skills".to_string());
        let skills = SkillRegistry::scan(skills_dir)?;
        let skills_catalog = skills.catalog();
        if !skills.is_empty() {
            let skills = Arc::new(std::sync::Mutex::new(skills));
            tools.register(Arc::new(SkillLoadTool { registry: skills.clone() }))?;
            crate::elog!("[registry] skill_load registered");
        }
        // memory 槽位:扩展连接时提前构造(RemoteMemoryStore),工具绑定槽位实现;
        // 无扩展时按 enabled 装配内置 InMemoryStore。
        let ext_memory = manifest.resolve("memory").extensions.first().cloned();
        let ext_memory_conn = ext_memory.as_ref().and_then(|e| connected(pipeline, &e.plugin, "memory"));
        let memory_slot: Option<Arc<dyn MemoryStore>> = match &ext_memory_conn {
            Some(conn) => Some(Arc::new(RemoteMemoryStore::new(conn.clone()))),
            None => {
                if let Some(ext) = &ext_memory {
                    missing(&ext.plugin, "memory", ext.required, ext.fallback)?;
                }
                on("memory").then(|| Arc::new(InMemoryStore::new()) as Arc<dyn MemoryStore>)
            }
        };

        // hooks 先于记忆工具构造：memory_write(memory_read) 的 Model 来源路径在工具内部
        // 过 on_memory_write(on_memory_read)——不注入的话模型路径会绕过记忆隐私策略。
        let hooks: Vec<Arc<dyn Hook>> = {
            let mut hs: Vec<Arc<dyn Hook>> = if on("hooks") {
                vec![Arc::new(LoggingHook) as Arc<dyn Hook>]
            } else {
                vec![]
            };
            for ext in &manifest.resolve("hooks").extensions {
                match connected(pipeline, &ext.plugin, "hooks") {
                    Some(conn) => hs.push(Arc::new(RemoteHook::new(conn))),
                    None => missing(&ext.plugin, "hooks", ext.required, ext.fallback)?,
                }
            }
            hs
        };

        // 异步 delegate 注册表 + 查询工具（先于 Runtime 构造——工具与运行时共享同一 Arc）。
        let async_delegates = crate::engine::run_loop::AsyncDelegateRegistry::new();
        let run_registry = std::sync::Arc::new(crate::engine::run_loop::RunRegistry::new());
        tools.register(Arc::new(crate::engine::run_loop::DelegateResultTool::new(async_delegates.clone())))?;
        tools.register(Arc::new(crate::engine::run_loop::BudgetReclaimTool::new(
            async_delegates.clone(),
            run_registry.clone(),
        )))?;
        tools.register(Arc::new(crate::engine::run_loop::BudgetGrantTool::new(
            async_delegates.clone(),
            run_registry.clone(),
        )))?;
        // 用户记忆工具：memory 槽位扩展连接时优先绑定槽位实现（简单 key/value 语义，
        // HybridMemoryStore 的高级格式不适用）；否则 AGENT_KIT_MEMORY=on 启用四格式混合存储。
        let mut memory_store: Option<Arc<HybridMemoryStore>> = None;
        if ext_memory_conn.is_some() {
            tools.register(Arc::new(SlotMemoryWriteTool::new(memory_slot.clone().expect("ext implies slot"), hooks.clone())))?;
            tools.register(Arc::new(SlotMemoryReadTool::new(memory_slot.clone().expect("ext implies slot"), hooks.clone())))?;
            crate::elog!("[registry] memory slot extension: memory_write/read tools bound to the slot; AGENT_KIT_MEMORY hybrid store ignored");
        } else if std::env::var("AGENT_KIT_MEMORY").map(|v| v == "on" || v == "true").unwrap_or(false) {
            let mem = Arc::new(HybridMemoryStore::from_env()?);
            memory_store = Some(mem.clone());
            tools.register(Arc::new(MemoryWriteTool::with_hooks(mem.clone(), hooks.clone())))?;
            tools.register(Arc::new(MemoryReadTool::with_hooks(mem, hooks.clone())))?;
            crate::elog!("[registry] memory tools registered (hooks attached)");
        }

        // RAG 内置检索（可选，环境变量 AGENT_KIT_RAG=on 启用）
        if std::env::var("AGENT_KIT_RAG").map(|v| v == "on" || v == "true").unwrap_or(false) {
            let retrieval = Arc::new(RetrievalStore::from_env()?);
            tools.register(Arc::new(RetrievalAddTool::new(retrieval.clone())))?;
            tools.register(Arc::new(RetrievalSearchTool::new(retrieval)))?;
            crate::elog!("[registry] RAG tools registered");
        }
        // tools.builtin = "mcp"：按 config.command/args 启动 MCP server 并注册发现的工具。
        if builtin("tools") == "mcp" {
            let cfg = manifest
                .resolve("tools")
                .config
                .ok_or_else(|| AgentError::Manifest("tools.builtin = 'mcp' requires config".to_string()))?;
            let mcp_cfg = crate::engine::mcp::McpConfig::from_value(&cfg)?;
            crate::engine::mcp::register_mcp_tools(&mut tools, &mcp_cfg)?;
        }
        for ext in &manifest.resolve("tools").extensions {
            match connected(pipeline, &ext.plugin, "tools") {
                Some(conn) => {
                    for spec in conn.tools.clone() {
                        tools.register(Arc::new(RemoteTool::new(conn.clone(), spec)))?;
                    }
                }
                None => missing(&ext.plugin, "tools", ext.required, ext.fallback)?,
            }
        }

        // context / state_store / sandbox：按清单的 builtin 名选择内置实例。
        // layered 的摘要器：echo(默认,确定性,测试/降级)或 llm(经当前模型层真实摘要)。
        let summarizer: Arc<dyn Summarizer> = match manifest.resolve("context").summarizer.as_deref() {
            Some("llm") => Arc::new(LlmSummarizer::new(llm.clone(), bus.clone(), metrics.clone())),
            _ => Arc::new(EchoSummarizer),
        };
        // context 扩展:管线代理——fallback 用**清单选择的内置组装器**(不是写死的 budget),
        // required 时运行期传输失败按 fail-closed 上抛;内置按 builtin 名路由。
        // layered 实例只构造一次并由 context 与 task_context 共享，保证熔断计数一致。
        let ext_context = manifest.resolve("context").extensions.first().cloned();
        let ext_context_connected = ext_context.as_ref().and_then(|e| connected(pipeline, &e.plugin, "context"));
        let layered_shared: Option<Arc<LayeredAssembler>> = if builtin("context") == "layered" {
            Some(Arc::new(LayeredAssembler {
                summarizer: Some(summarizer.clone()),
                ..LayeredAssembler::default()
            }))
        } else {
            None
        };
        let builtin_context: Arc<dyn ContextAssembler> = match builtin("context").as_str() {
            "simple" => Arc::new(SimpleAssembler::default()),
            "layered" => layered_shared.clone().expect("layered initialized") as Arc<dyn ContextAssembler>,
            _ => Arc::new(BudgetAssembler),
        };
        let remote_context: Option<Arc<RemoteContextAssembler>> = ext_context_connected.map(|conn| {
            let required = ext_context.as_ref().map(|e| e.required).unwrap_or(false);
            Arc::new(RemoteContextAssembler::with_fallback(conn, required, builtin_context.clone()))
        });
        let context: Arc<dyn ContextAssembler> = match &remote_context {
            Some(rc) => rc.clone(),
            None => builtin_context,
        };
        let mut sqlite_handle: Option<Arc<SqliteStateStore>> = None;
        // state_store 扩展:检查点/草稿区转发(错误透传;事件持久化/run_index/引用日志在本地日志库)。
        let ext_state_store = manifest.resolve("state_store").extensions.first().cloned();
        let remote_state_store = ext_state_store.as_ref().and_then(|e| connected(pipeline, &e.plugin, "state_store"));
        let state_store: Arc<dyn StateStore> =
            match remote_state_store {
                Some(conn) => Arc::new(RemoteStateStore::new(conn)),
                None => {
                    if let Some(ext) = &ext_state_store {
                        missing(&ext.plugin, "state_store", ext.required, ext.fallback)?;
                    }
                    match builtin("state_store").as_str() {
                        "file" => Arc::new(FileStateStore::from_env()),
                        "sqlite" => {
                            let s = Arc::new(SqliteStateStore::from_env()?);
                            sqlite_handle = Some(s.clone());
                            s
                        }
                        _ => Arc::new(InMemoryStateStore::new()),
                    }
                }
            };
        // 本地 sqlite 日志库：检查点后端不决定可观测性与 GC。
        // - 内置 sqlite：复用检查点库（runs/events/blob_refs 同库）；
        // - 其他后端（in_memory/file/远端）：额外开 `<state_dir>/agent-kit.db` 存
        //   事件流 + run_index + blob 引用日志——attribute/inspect 全后端可用，
        //   **blob GC 的 journal 也由此真正接线**（历史缺陷：remote/file/in_memory
        //   下 journal 从不写入，启动 GC 的引用集合为空，曾把全部溢盘文件当孤儿删除）。
        let local_sqlite: Option<Arc<SqliteStateStore>> = if sqlite_handle.is_some() {
            sqlite_handle.clone()
        } else {
            match SqliteStateStore::from_env() {
                Ok(s) => {
                    crate::elog!("[registry] local sqlite event log enabled (events/run_index/blob journal for GC)");
                    Some(Arc::new(s))
                }
                Err(e) => {
                    crate::elog!("[registry] local event log unavailable ({e}); inspect/attribute 无数据, blob GC 跳过删除");
                    None
                }
            }
        };
        let state = Arc::new(StateManager::with_sqlite(state_store, local_sqlite.clone()));
        if let Some(store) = local_sqlite.clone() {
            // 事件持久化走**有界异步队列 + 批量事务**：发布线程（运行热路径）不做磁盘 IO；
            // 写线程每次最多排干 128 条事件打入单个 SQLite 事务（消除逐条事务开销与二次 JSON 序列化）。
            // 队列满（4096 条积压）丢弃新事件并告警一次（回放/归因是尽力而为，进程终止丢尾部）。
            let (event_tx, event_rx) = std::sync::mpsc::sync_channel::<(String, String)>(4096);
            std::thread::spawn(move || {
                let mut batch: Vec<(String, String)> = Vec::with_capacity(128);
                while let Ok(first) = event_rx.recv() {
                    batch.clear();
                    batch.push(first);
                    while batch.len() < 128 {
                        match event_rx.try_recv() {
                            Ok(item) => batch.push(item),
                            Err(_) => break,
                        }
                    }
                    let _ = store.save_events_batch(&batch);
                    // run_index 不在这里维护：StateManager::save 在每次检查点时
                    // 同步 upsert（含 steps/status），是权威源。若由事件线程更新，
                    // 队列积压时旧的 run_started 会把已完成的 status 写回 running。
                }
            });
            let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            bus.subscribe(Box::new(move |e| {
                if let Ok(json) = serde_json::to_string(e) {
                    let rid = e.run_id().to_string();
                    // **try_send**：队列满时丢弃新事件而不是阻塞发布线程——
                    // 运行热路径绝不能被慢磁盘反压（回放/归因是尽力而为）。
                    if event_tx.try_send((rid, json)).is_err()
                        && !dropped.swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        crate::elog!("[registry] WARNING: 事件持久化队列满/写线程退出——后续事件不再落盘（回放尽力而为）");
                    }
                }
            }));
            crate::elog!("[registry] event persistence enabled (async bounded batched queue)");
        }
        // 审计日志（可选）：AGENT_KIT_AUDIT_LOG 指向 JSONL 文件时，把治理相关事件
        // （run/tool/suspend/resume/fail）追加落盘，按大小滚动——审批与工具调用可追溯。
        if let Some(audit) = crate::engine::audit::AuditLog::from_env() {
            bus.subscribe(Box::new(move |e| {
                // 先按 Event 枚举分支过滤，避免高频 LlmDelta 等非审计事件触发无用的 JSON 序列化。
                if !crate::engine::audit::AuditLog::is_audited_event(e) {
                    return;
                }
                if let Ok(v) = serde_json::to_value(e) {
                    audit.record(&v);
                }
            }));
            crate::elog!("[audit] enabled");
        }
        let team_notes = Arc::new(crate::engine::team_notes::TeamNotes::new(state.clone()));
        tools.register(Arc::new(TeamNoteWrite::new(team_notes.clone())))?;
        tools.register(Arc::new(TeamNoteRead::new(team_notes.clone())))?;
        // typed channels：会话级结构化协作状态（schema 校验 + 合并语义）；
        // 写/读共享同一把锁，同一 Runtime 的读写顺序可见。
        let channels_lock = Arc::new(std::sync::Mutex::new(()));
        tools.register(Arc::new(crate::engine::channels::ChannelWriteTool::with_lock(state.clone(), channels_lock.clone())))?;
        tools.register(Arc::new(crate::engine::channels::ChannelReadTool::with_lock(state.clone(), channels_lock)))?;
        // tool_detail(§4.4 索引模式配套):全部工具注册完成后以快照构造。
        tools.register(Arc::new(crate::engine::tool_registry::ToolDetailTool {
            specs: tools.specs(),
        }))?;

        // BlobStore 回收（后台，周期执行）：
        // 纯 journal + TTL 判定——StateManager::save 每次把当前引用刷进本地 sqlite
        // （blob_refs 表，全后端接线），GC 保留日志中出现且未过 TTL 的文件，其余删除。
        // **空日志保护**：journal 读不到或为空时跳过删除——引用日志被误删/数据库
        // 尚未写入时，绝不把全部溢盘文件当孤儿（历史缺陷：journal 未接线时启动 GC
        // 曾清空整个 blobs 目录）。TTL 由 AGENT_KIT_BLOB_TTL_MS 控制（缺省 7 天），
        // 周期由 AGENT_KIT_BLOB_GC_INTERVAL_SECS 控制（缺省 3600，0 = 仅启动一次）。
        // 事件保留期：AGENT_KIT_EVENT_RETENTION_DAYS（缺省 30，0 = 永久）。
        {
            let blobs_for_gc = blobs.clone();
            let sql_for_gc = local_sqlite.clone();
            let ttl_ms: i64 = std::env::var("AGENT_KIT_BLOB_TTL_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(7 * 24 * 60 * 60 * 1000);
            let retention_days: i64 = std::env::var("AGENT_KIT_EVENT_RETENTION_DAYS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(30);
            let interval_secs: u64 = std::env::var("AGENT_KIT_BLOB_GC_INTERVAL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(3600);
            std::thread::spawn(move || loop {
                if let Some(sql) = sql_for_gc.as_ref() {
                    if retention_days > 0 {
                        let cutoff = now_ms() - retention_days * 24 * 60 * 60 * 1000;
                        let _ = sql.delete_events_before(cutoff);
                        let _ = sql.delete_run_index_before(cutoff);
                    }
                    let removed = blob_gc_pass(&blobs_for_gc, sql, ttl_ms);
                    if removed > 0 {
                        crate::elog!("[blobs] GC removed {removed} orphaned file(s)");
                    }
                }
                if interval_secs == 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(interval_secs));
            });
        }

        async_delegates.set_persistence(state.clone());

        Ok(Runtime {
            bus,
            state,
            limits: manifest.limits.clone(),
            profiles: manifest.profiles.clone(),
            llm,
            llm_models,
            builtin_llm,
            async_delegates,
            run_registry,
            team_notes,
            tools,
            context,
            blobs,
            todos,
            metrics,
            memory_store,
            task_context: match (&remote_context, &layered_shared) {
                (Some(rc), _) => Some(rc.clone() as Arc<dyn crate::contracts::TaskAwareAssembler>),
                (None, Some(layered)) => Some(layered.clone() as Arc<dyn crate::contracts::TaskAwareAssembler>),
                _ => None,
            },
            skills_catalog,
            memory: memory_slot,
            planner: {
                let ext_planner = manifest.resolve("planner").extensions.first().cloned();
                match ext_planner.as_ref().and_then(|e| connected(pipeline, &e.plugin, "planner")) {
                    Some(conn) => Some(Arc::new(RemotePlanner::new(conn)) as Arc<dyn Planner>),
                    None => {
                        if let Some(ext) = &ext_planner {
                            missing(&ext.plugin, "planner", ext.required, ext.fallback)?;
                        }
                        on("planner").then(|| Arc::new(NoopPlanner) as Arc<dyn Planner>)
                    }
                }
            },
            sandbox,
            policy: {
                // 与 llm/tools 相同的 required/fallback 语义：声明了权限扩展但插件未接入时，
                // required 或 fallback:fail → 装配失败；否则记录日志并降级到内置策略。
                // （此前未接通时静默降级，required 声明对 permission 不生效。）
                let ext = manifest.resolve("permission").extensions.first().cloned();
                match ext.as_ref().and_then(|e| connected(pipeline, &e.plugin, "permission")) {
                    Some(conn) => Arc::new(RemotePermission::new(conn)),
                    None => {
                        if let Some(ext) = &ext {
                            missing(&ext.plugin, "permission", ext.required, ext.fallback)?;
                        }
                        match builtin("permission").as_str() {
                            "rbac" => Arc::new(RbacPolicy::new(manifest.roles.clone())),
                            _ => Arc::new(ReadOnlyPolicy),
                        }
                    }
                }
            },
            tracer: {
                let ext_tracer = manifest.resolve("tracer").extensions.first().cloned();
                match ext_tracer.as_ref().and_then(|e| connected(pipeline, &e.plugin, "tracer")) {
                    Some(conn) => Some(Arc::new(RemoteTracer::new(conn)) as Arc<dyn Tracer>),
                    None => {
                        if let Some(ext) = &ext_tracer {
                            missing(&ext.plugin, "tracer", ext.required, ext.fallback)?;
                        }
                        on("tracer").then(|| {
                            let cfg = manifest.resolve("tracer");
                            // 显式 builtin 优先于环境变量；仅"未显式配置"时由
                            // OTEL_EXPORTER_OTLP_ENDPOINT 自动选择 otlp。
                            let explicit = manifest
                                .layers
                                .get("policy")
                                .and_then(|m| m.get("tracer"))
                                .and_then(|c| c.builtin.as_deref());
                            let otlp = cfg.builtin == "otlp"
                                || (explicit.is_none() && std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_ok());
                            if otlp {
                                match crate::defaults::OtlpTracer::from_env() {
                                    Ok(t) => Arc::new(t) as Arc<dyn Tracer>,
                                    Err(e) => {
                                        crate::elog!("[otlp] disabled ({e}); falling back to stderr tracer");
                                        Arc::new(StderrTracer) as Arc<dyn Tracer>
                                    }
                                }
                            } else {
                                Arc::new(StderrTracer) as Arc<dyn Tracer>
                            }
                        })
                    }
                }
            },
            guardrails: {
                let cfg = manifest.resolve("guardrails");
                let mut gs: Vec<Arc<dyn Guardrail>> = Vec::new();
                if cfg.enabled {
                    if cfg.builtin == "rules" {
                        if let Some(cfgv) = &cfg.config {
                            if let Some(r) = crate::defaults::RulesGuardrail::from_config(cfgv)? {
                                gs.push(Arc::new(r));
                            }
                        }
                    }
                    for ext in &cfg.extensions {
                        match connected(pipeline, &ext.plugin, "guardrails") {
                            Some(conn) => gs.push(Arc::new(RemoteGuardrail::new(conn))),
                            None => missing(&ext.plugin, "guardrails", ext.required, ext.fallback)?,
                        }
                    }
                }
                gs
            },
            hooks,
            evaluator: {
                let ext_evals = manifest.resolve("evals").extensions.first().cloned();
                match ext_evals.as_ref().and_then(|e| connected(pipeline, &e.plugin, "evals")) {
                    Some(conn) => Some(Arc::new(RemoteEvaluator::new(conn)) as Arc<dyn Evaluator>),
                    None => {
                        if let Some(ext) = &ext_evals {
                            missing(&ext.plugin, "evals", ext.required, ext.fallback)?;
                        }
                        on("evals").then(|| Arc::new(ContainsEvaluator) as Arc<dyn Evaluator>)
                    }
                }
            },
            frontend,
        })
    }

    /// profile 的模型：profile.llm 指向命名模型，未声明/未知名回退全局主模型。
    pub fn llm_for(&self, profile: &Profile) -> Arc<dyn LlmProvider> {
        match &profile.llm {
            // 显式选内置 echo（配置文档承诺的 "builtin" 值）——不落入缺键回退主模型的兜底
            Some(name) if name == "builtin" => self.builtin_llm.clone(),
            Some(name) => self.llm_models.get(name).cloned().unwrap_or_else(|| self.llm.clone()),
            None => self.llm.clone(),
        }
    }

    /// 取 profile；`default` 未声明时用缺省值。
    pub fn profile(&self, name: &str) -> Result<Profile> {
        match self.profiles.get(name) {
            Some(p) => Ok(p.clone()),
            None if name == "default" => Ok(Profile::default()),
            None => Err(AgentError::Manifest(format!("unknown profile '{name}'"))),
        }
    }

    pub fn trace(&self, ctx: &CallCtx, name: &str, detail: &str) {
        if let Some(t) = &self.tracer {
            t.span(ctx, name, detail);
        }
    }

    /// 便捷入口：用 `default` profile 跑一个新会话。
    pub fn run(&self, input: &str) -> Result<RunState> {
        run_loop::start(self, RunRequest::new(input))
    }

    /// 便捷入口：指定 profile 跑一个新会话。
    pub fn run_with_profile(&self, input: &str, profile: &str) -> Result<RunState> {
        run_loop::start(self, RunRequest { input: input.to_string(), profile: Some(profile.to_string()), session_id: None, roles: vec![], parent: None, continue_session: false })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defaults::SqliteStateStore;

    #[test]
    fn blob_gc_pass_keeps_fresh_refs_and_never_deletes_on_empty_journal() {
        let base = std::env::temp_dir().join(format!(
            "gc-pass-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        std::fs::create_dir_all(&base).unwrap();
        let blobs = BlobStore::new(base.join("blobs"));
        let sql = SqliteStateStore::new(base.join("log.db")).unwrap();

        // 空日志保护：journal 为空时绝不删除任何文件（日志库被误删场景）
        let r = blobs.spill("fresh content").unwrap();
        assert_eq!(blob_gc_pass(&blobs, &sql, 1000), 0, "空 journal → 跳过删除");
        assert!(blobs.read(&r.id).is_ok(), "空日志不得删除溢盘文件");

        // 正常 pass：journal 里的新鲜引用保留，孤儿删除
        sql.blob_touch(std::slice::from_ref(&r.id), now_ms()).unwrap();
        std::fs::write(base.join("blobs").join("b-orphan1234567890.txt"), "orphan").unwrap();
        let removed = blob_gc_pass(&blobs, &sql, 60_000);
        assert_eq!(removed, 1, "只删孤儿");
        assert!(blobs.read(&r.id).is_ok());
        assert!(!base.join("blobs").join("b-orphan1234567890.txt").exists());

        // 过期：last_seen 落到 TTL 窗口之外 → journal 中的引用也删除，
        // 且对应 journal 行被修剪（防日志库膨胀）
        let _ = sql.blob_touch(std::slice::from_ref(&r.id), now_ms() - 60_000);
        let removed2 = blob_gc_pass(&blobs, &sql, 1_000);
        assert_eq!(removed2, 1);
        assert!(sql.blob_journal().unwrap().is_empty(), "过期行应被修剪");

        // 健康守卫：只要发生过写失败就停用删除（锁存到重启）
        assert!(gc_blocked_by_journal_errors(1));
        assert!(!gc_blocked_by_journal_errors(0), "无失败 → 正常回收");
        std::fs::remove_dir_all(&base).ok();
    }
}
