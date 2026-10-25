//! 装配：按 manifest 把每个槽位接上"内置实例"或"经管线转发的扩展实现"。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::manifest::{Fallback, Limits, Manifest, Profile};
use crate::contracts::*;
use crate::defaults::*;
use crate::engine::blobs::{BlobStore, ReadReferenceTool};
use crate::engine::events::EventBus;
use crate::engine::remote::{RemoteHook, RemoteLlm, RemotePermission, RemoteTool};
use crate::engine::run_loop::{self, RunRequest};
use crate::engine::state::StateManager;
use crate::engine::team_notes::{TeamNoteRead, TeamNoteWrite, TeamNotes};
use crate::engine::coding::{CodeSearch, GitCommit, GitDiff, GitStatus};
use crate::engine::files::{FileEditTool, FileReadTool, FileWriteTool};
use crate::engine::memory::{HybridMemoryStore, MemoryReadTool, MemoryWriteTool};
use crate::engine::skills::{SkillLoadTool, SkillRegistry};
use crate::engine::retrieval::{RetrievalAddTool, RetrievalSearchTool, RetrievalStore};
use crate::engine::todos::{TodoBoard, TodoWriteTool};
use crate::engine::tool_registry::ToolRegistry;
use crate::engine::transport::{PipelineServer, PluginConn};
use crate::error::{AgentError, Result};

/// 装配好的运行时：引擎自己持有的部分（事件总线、状态、限制、profiles）加上各槽位的实现。
pub struct Runtime {
    pub bus: Arc<EventBus>,
    pub state: Arc<StateManager>,
    pub limits: Limits,
    pub profiles: BTreeMap<String, Profile>,
    pub llm: Arc<dyn LlmProvider>,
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

        // tools：多实现槽位，add。内置 clock（时钟）与 read_reference（大结果按需读取）。
        let blobs = Arc::new(BlobStore::from_env());
        let todos = Arc::new(TodoBoard::new());
        let metrics = crate::engine::metrics::shared_metrics();
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(ClockTool))?;
        tools.register(Arc::new(ReadReferenceTool::new(blobs.clone())))?;
        tools.register(Arc::new(TodoWriteTool::new(todos.clone(), bus.clone())))?;

        // 文件编辑三件套（始终注册——通用 Agent 的基座工具,受 RBAC 管控）
        tools.register(Arc::new(FileReadTool))?;
        tools.register(Arc::new(FileEditTool))?;
        tools.register(Arc::new(FileWriteTool))?;

        // Coding 工具包:git 三件套 + 代码搜索(AGENT_KIT_CODING=on 时注册)
        if std::env::var("AGENT_KIT_CODING").map(|v| v == "on" || v == "true").unwrap_or(false) {
            tools.register(Arc::new(GitStatus))?;
            tools.register(Arc::new(GitDiff))?;
            tools.register(Arc::new(GitCommit))?;
            tools.register(Arc::new(CodeSearch))?;
            crate::elog!("[registry] coding tools registered");
        }

        // Skills 渐进披露（可选，AGENT_KIT_SKILLS_DIR 指向 skills 目录）
        let skills = SkillRegistry::scan(
            std::env::var("AGENT_KIT_SKILLS_DIR").unwrap_or_else(|_| "skills".to_string())
        )?;
        if !skills.is_empty() {
            let skills = Arc::new(std::sync::Mutex::new(skills));
            tools.register(Arc::new(SkillLoadTool { registry: skills.clone() }))?;
            crate::elog!("[registry] skill_load registered");
        }
        // 用户记忆（可选，环境变量 AGENT_KIT_MEMORY=on 启用四格式混合存储）
        let mut memory_store: Option<Arc<HybridMemoryStore>> = None;
        if std::env::var("AGENT_KIT_MEMORY").map(|v| v == "on" || v == "true").unwrap_or(false) {
            let mem = Arc::new(HybridMemoryStore::from_env()?);
            memory_store = Some(mem.clone());
            tools.register(Arc::new(MemoryWriteTool::new(mem.clone())))?;
            tools.register(Arc::new(MemoryReadTool::new(mem)))?;
            crate::elog!("[registry] memory tools registered");
        }

        // RAG 内置检索（可选，环境变量 AGENT_KIT_RAG=on 启用）
        if std::env::var("AGENT_KIT_RAG").map(|v| v == "on" || v == "true").unwrap_or(false) {
            let retrieval = Arc::new(RetrievalStore::from_env()?);
            tools.register(Arc::new(RetrievalAddTool::new(retrieval.clone())))?;
            tools.register(Arc::new(RetrievalSearchTool::new(retrieval)))?;
            crate::elog!("[registry] RAG tools registered");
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
        let context: Arc<dyn ContextAssembler> = match builtin("context").as_str() {
            "simple" => Arc::new(SimpleAssembler::default()),
            "layered" => Arc::new(LayeredAssembler {
                summarizer: Some(Arc::new(EchoSummarizer)),
                ..LayeredAssembler::default()
            }),
            _ => Arc::new(BudgetAssembler),
        };
        let mut sqlite_handle: Option<Arc<SqliteStateStore>> = None;
        let state_store: Arc<dyn StateStore> = match builtin("state_store").as_str() {
            "file" => Arc::new(FileStateStore::from_env()),
            "sqlite" => {
                let s = Arc::new(SqliteStateStore::from_env()?);
                sqlite_handle = Some(s.clone());
                s
            }
            _ => Arc::new(InMemoryStateStore::new()),
        };
        let sandbox: Option<Arc<dyn Sandbox>> = match (on("sandbox"), builtin("sandbox").as_str()) {
            (false, _) => None,
            (true, "local") => Some(Arc::new(LocalSandbox::from_env())),
            (true, _) => Some(Arc::new(DenySandbox)),
        };

        // 事件流持久化:sqlite 后端时订阅总线逐事件落盘(attribute 命令的数据来源)。
        let state = Arc::new(StateManager::with_sqlite(state_store, sqlite_handle));
        if builtin("state_store") == "sqlite" {
            if let Ok(store) = SqliteStateStore::from_env() {
                let store = Arc::new(store);
                bus.subscribe(Box::new(move |e| {
                    if let Ok(v) = serde_json::to_value(e) {
                        let rid = v.get("run_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let _ = store.save_event(&rid, &v);
                    }
                }));
                crate::elog!("[registry] event persistence enabled");
            }
        }
        tools.register(Arc::new(TeamNoteWrite::new(TeamNotes::new(state.clone()))))?;
        tools.register(Arc::new(TeamNoteRead::new(TeamNotes::new(state.clone()))))?;
        // tool_detail(§4.4 索引模式配套):全部工具注册完成后以快照构造。
        tools.register(Arc::new(crate::engine::tool_registry::ToolDetailTool {
            specs: tools.specs(),
        }))?;

        // BlobStore 启动回收:扫活跃 RunState 的引用 id,删无主溢盘文件(后台,不阻塞装配)。
        {
            let blobs_for_gc = blobs.clone();
            let state_for_gc = state.clone();
            std::thread::spawn(move || {
                let mut refs = std::collections::BTreeSet::new();
                if let Some(sqlite) = state_for_gc.sqlite() {
                    if let Ok(runs) = sqlite.all_run_ids() {
                        for rid in runs {
                            if let Ok(Some(st)) = sqlite.load_run(&rid) {
                                for id in crate::engine::blobs::BlobStore::refs_in_state(&st) {
                                    refs.insert(id);
                                }
                            }
                        }
                    }
                }
                let _ = blobs_for_gc.cleanup_orphans(&refs);
            });
        }

        Ok(Runtime {
            bus,
            state,
            limits: manifest.limits.clone(),
            profiles: manifest.profiles.clone(),
            llm,
            tools,
            context,
            blobs,
            todos,
            metrics,
            memory_store,
            task_context: match builtin("context").as_str() {
                "layered" => Some(Arc::new(LayeredAssembler {
                    summarizer: Some(Arc::new(EchoSummarizer)),
                    ..LayeredAssembler::default()
                }) as Arc<dyn crate::contracts::TaskAwareAssembler>),
                _ => None,
            },
            skills_catalog: crate::engine::skills::SkillRegistry::scan(
                std::env::var("AGENT_KIT_SKILLS_DIR").unwrap_or_default()).ok()
                .and_then(|r| r.catalog()),
            memory: on("memory").then(|| Arc::new(InMemoryStore::new()) as Arc<dyn MemoryStore>),
            planner: on("planner").then(|| Arc::new(NoopPlanner) as Arc<dyn Planner>),
            sandbox,
            policy: match manifest.resolve("permission").extensions.first().and_then(|ext| {
                connected(pipeline, &ext.plugin, "permission")
            }) {
                Some(conn) => Arc::new(RemotePermission::new(conn)),
                None => match builtin("permission").as_str() {
                    "rbac" => Arc::new(RbacPolicy::new(manifest.roles.clone())),
                    _ => Arc::new(ReadOnlyPolicy),
                },
            },
            tracer: on("tracer").then(|| Arc::new(StderrTracer) as Arc<dyn Tracer>),
            hooks: {
                let mut hs: Vec<Arc<dyn Hook>> = if on("hooks") {
                    vec![Arc::new(LoggingHook) as Arc<dyn Hook>]
                } else {
                    vec![]
                };
                for ext in &manifest.resolve("hooks").extensions {
                    if let Some(conn) = connected(pipeline, &ext.plugin, "hooks") {
                        hs.push(Arc::new(RemoteHook::new(conn)));
                    }
                }
                hs
            },
            evaluator: on("evals").then(|| Arc::new(ContainsEvaluator) as Arc<dyn Evaluator>),
            frontend,
        })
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
}
