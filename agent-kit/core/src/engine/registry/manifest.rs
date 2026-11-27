//! manifest.json 能力清单：控制每一层启用哪些功能模块，以及哪些扩展实现注册到哪个槽位。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::contracts::{ModelParams, RoleTable};
use crate::error::{AgentError, Result};
use super::slots::{self, Cardinality};

pub const MANIFEST_VERSION: u32 = 1;
pub const PROTOCOL_VERSION: u32 = 1;

/// 扩展语义：替换槽位 / 新增实现 / 拦截。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Replace,
    Add,
    Intercept,
}

/// 扩展不可用时的行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fallback {
    /// 回退到内置实现。
    #[default]
    Builtin,
    /// 直接失败。
    Fail,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionConfig {
    pub plugin: String,
    pub mode: Mode,
    /// 启动时必须连上，否则启动失败。
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub fallback: Fallback,
    /// 降级链(llm 槽位):失败后按序尝试这些插件名的 llm 实现。
    /// 例: ["backup-openai", "local-ollama"];链尾自动追加 builtin(fallback=builtin 时)。
    #[serde(default)]
    pub fallback_to: Vec<String>,
    /// llm 槽位专用：命名模型标签——profile.llm 按此引用。带 model 的扩展不占
    /// 单实现基数（与 fallback_to 链节点同类），主模型是不带 model 的那个扩展。
    #[serde(default)]
    pub model: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleConfig {
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub builtin: Option<String>,
    #[serde(default)]
    pub extensions: Vec<ExtensionConfig>,
    /// context 槽位专用：layered 内置的摘要器选择——`echo`(默认,确定性)或
    /// `llm`(经当前模型层真实摘要)。其他槽位忽略。
    #[serde(default)]
    pub summarizer: Option<String>,
    /// 内置实现自己的配置（当前仅 tools.builtin = "mcp" 使用：
    /// `{command, args, default_side_effect, side_effects: {tool: effect}}`）。
    #[serde(default)]
    pub config: Option<serde_json::Value>,
}

impl Default for ModuleConfig {
    fn default() -> Self {
        ModuleConfig { enabled: true, builtin: None, extensions: vec![], summarizer: None, config: None }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// Prometheus /metrics 端口（不启用 = None）。环境变量 AGENT_KIT_METRICS_PORT 优先。
    #[serde(default)]
    pub metrics_port: Option<u16>,
}

fn default_listen() -> String {
    "127.0.0.1:7878".to_string()
}
fn default_connect_timeout_ms() -> u64 {
    5000
}

impl Default for PipelineConfig {
    fn default() -> Self {
        PipelineConfig { listen: default_listen(), connect_timeout_ms: default_connect_timeout_ms(), metrics_port: None }
    }
}

/// 引擎的硬限制，整棵运行树共享。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// 整棵运行树（含所有子运行）最多调用模型多少次。
    #[serde(default = "default_total_steps")]
    pub total_steps: u32,
    /// 子运行最大嵌套深度，根运行深度为 0。
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    /// 一次运行的总时限；0 表示不限。
    #[serde(default)]
    pub run_timeout_ms: u64,
    /// 远程模型层单次调用的超时。
    #[serde(default = "default_llm_timeout_ms")]
    pub llm_timeout_ms: u64,
    /// 同一步内只读工具的并行度上限；1 表示串行。写类工具始终串行。
    #[serde(default = "default_parallel_tools")]
    pub parallel_tools: u32,
    /// 远程模型层失败后的重试次数（指数退避；0 不重试）。
    #[serde(default)]
    pub llm_retries: u32,
    /// 上下文组装的字符预算（约 4 字符 ≈ 1 token）；0 表示不限。
    #[serde(default = "default_context_budget")]
    pub context_budget: u64,
    /// 工具结果超过这么多字节即溢盘为引用，历史只留摘要；0 表示关闭。
    #[serde(default = "default_result_ref_bytes")]
    pub result_ref_bytes: u64,
    /// 整棵运行树最多消耗的 token 数（provider 上报口径）；0 表示不限。
    #[serde(default)]
    pub max_tokens_per_run: u64,
    /// 整棵运行树最多消耗的成本（美元）；0 表示不限。需 profile.pricing 才能计算。
    #[serde(default)]
    pub max_cost_usd_per_run: f64,
}

/// 每 1000 token 的价格（美元），按 profile 配置；用于成本预算与事件。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPricing {
    #[serde(default)]
    pub input_per_1k: f64,
    #[serde(default)]
    pub output_per_1k: f64,
    #[serde(default)]
    pub cached_input_per_1k: f64,
}

fn default_total_steps() -> u32 {
    32
}
fn default_max_depth() -> u32 {
    3
}
fn default_llm_timeout_ms() -> u64 {
    120_000
}
fn default_parallel_tools() -> u32 {
    4
}
fn default_context_budget() -> u64 {
    24_000
}
fn default_result_ref_bytes() -> u64 {
    65_536
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            total_steps: 32,
            max_depth: 3,
            run_timeout_ms: 0,
            llm_timeout_ms: 120_000,
            parallel_tools: 4,
            llm_retries: 0,
            context_budget: 24_000,
            result_ref_bytes: 65_536,
            max_tokens_per_run: 0,
            max_cost_usd_per_run: 0.0,
        }
    }
}

/// 运行描述：子智能体靠配置而不是写代码。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// 工具白名单；不写表示全部可用（包括 `delegate`）。
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    /// 这个 profile 的单次运行最多调用模型多少次。
    #[serde(default = "default_profile_steps")]
    pub max_steps: u32,
    /// 该 profile 指派的角色（RBAC），与运行请求声明的角色取并集。
    #[serde(default)]
    pub roles: Vec<String>,
    /// 反思评审门：答案先经 critic profile 的子运行审查，未通过则带反馈修订。
    #[serde(default)]
    pub review: Option<ReviewCfg>,
    /// 压缩策略的任务相关性（§2.7.5）。
    #[serde(default)]
    pub compression: Option<CompressionMode>,
    /// 运行结束自动评测：expect 交 evaluator 判分，事件 `eval_completed` 供流水线/回归门消费；
    /// require_pass 为真时未通过会使该 run 失败。
    #[serde(default)]
    pub eval: Option<EvalCfg>,
    /// 该 profile 使用的模型（llm 槽位带 `model` 标签的扩展名，或 "builtin"）。
    /// 未声明时用全局主模型。
    #[serde(default)]
    pub llm: Option<String>,
    /// 单次模型调用的采样参数（temperature/top_p/max_tokens/stop/tool_choice/...）。
    #[serde(default)]
    pub model_params: Option<ModelParams>,
    /// 结构化输出 JSON Schema：引擎在最终答案上校验，失败触发一次纠正轮。
    #[serde(default)]
    pub output_schema: Option<serde_json::Value>,
    /// 成本预算的计价表（每 1000 token 美元）；未配置时成本按 0 计。
    #[serde(default)]
    pub pricing: Option<ModelPricing>,
}

/// profile 级自动评测配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvalCfg {
    pub expect: String,
    #[serde(default)]
    pub require_pass: bool,
}

/// 压缩任务相关性策略：不同任务类型应保留不同维度的信息。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionMode {
    /// 检索类任务保留广度（多个来源的关键信息都保留）。
    #[default]
    Breadth,
    /// 分析类任务保留深度（核心逻辑链和证据链完整保留）。
    Depth,
    /// 创作类任务保留灵感触发点（新颖的观点和表述保留）。
    Inspiration,
}

/// 评审门配置：critic 是 profile 名（其系统提示定义批评标准——策略），
/// 循环与次数硬顶是机制。critic 回答以 PASS 开头即通过。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewCfg {
    pub critic: String,
    #[serde(default = "default_max_revisions")]
    pub max_revisions: u32,
}

fn default_max_revisions() -> u32 {
    2
}

fn default_profile_steps() -> u32 {
    8
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            system_prompt: None,
            tools: None,
            max_steps: 8,
            roles: vec![],
            review: None,
            compression: None,
            eval: None,
            llm: None,
            model_params: None,
            output_schema: None,
            pricing: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub manifest_version: u32,
    pub protocol_version: u32,
    #[serde(default)]
    pub pipeline: PipelineConfig,
    #[serde(default)]
    pub limits: Limits,
    /// 名为 `default` 的 profile 可省略，缺省为"全部工具、8 步"。
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    /// RBAC 角色表：角色名 -> allow/ask/deny 规则。
    #[serde(default)]
    pub roles: RoleTable,
    /// layer -> module -> 配置。没写的模块按"启用 + 默认内置实现"处理。
    #[serde(default)]
    pub layers: BTreeMap<String, BTreeMap<String, ModuleConfig>>,
}

/// 补全默认值后的单个槽位配置。
#[derive(Debug, Clone)]
pub struct Resolved {
    pub enabled: bool,
    pub builtin: String,
    pub extensions: Vec<ExtensionConfig>,
    pub summarizer: Option<String>,
    pub config: Option<serde_json::Value>,
}

impl Manifest {
    pub fn load(path: impl AsRef<Path>) -> Result<Manifest> {
        let path = path.as_ref();
        let text = fs::read_to_string(path)
            .map_err(|e| AgentError::Manifest(format!("cannot read {}: {e}", path.display())))?;
        // 主格式 TOML;按扩展名分派,扩展名缺失或非常规时按内容嗅探(首字符 '{' 即 JSON)。
        match path.extension().and_then(|e| e.to_str()) {
            Some("toml") => Self::parse_toml(&text),
            Some("json") => Self::parse(&text),
            _ => Self::parse_any(&text),
        }
    }

    pub fn parse(text: &str) -> Result<Manifest> {
        serde_json::from_str(text).map_err(|e| AgentError::Manifest(format!("invalid manifest.json: {e}")))
    }

    pub fn parse_toml(text: &str) -> Result<Manifest> {
        toml::from_str(text).map_err(|e| AgentError::Manifest(format!("invalid manifest.toml: {e}")))
    }

    /// 无扩展名/未知扩展名时按内容嗅探:首个非空白字符是 '{' 视为 JSON,否则 TOML。
    pub fn parse_any(text: &str) -> Result<Manifest> {
        if text.trim_start().starts_with('{') {
            Self::parse(text)
        } else {
            Self::parse_toml(text)
        }
    }

    /// 取一个 profile；`default` 未声明时用缺省值，其他名字不存在则返回 `None`。
    pub fn profile(&self, name: &str) -> Option<Profile> {
        match self.profiles.get(name) {
            Some(p) => Some(p.clone()),
            None if name == "default" => Some(Profile::default()),
            None => None,
        }
    }

    /// 取某个槽位补全默认值后的配置。`slot` 必须是 [`slots::SLOTS`] 中存在的名字。
    pub fn resolve(&self, slot: &str) -> Resolved {
        let def = slots::find(slot).unwrap_or_else(|| panic!("unknown slot '{slot}'"));
        let cfg = self
            .layers
            .get(def.layer)
            .and_then(|modules| modules.get(slot))
            .cloned()
            .unwrap_or_default();
        Resolved {
            enabled: cfg.enabled,
            builtin: cfg.builtin.unwrap_or_else(|| def.builtins[0].to_string()),
            extensions: cfg.extensions,
            summarizer: cfg.summarizer,
            config: cfg.config,
        }
    }

    /// 清单中声明的所有插件 -> 是否 required。
    pub fn declared_plugins(&self) -> BTreeMap<String, bool> {
        let mut out: BTreeMap<String, bool> = BTreeMap::new();
        for modules in self.layers.values() {
            for cfg in modules.values() {
                if !cfg.enabled {
                    continue;
                }
                for ext in &cfg.extensions {
                    let e = out.entry(ext.plugin.clone()).or_insert(false);
                    *e = *e || ext.required;
                    // 降级链节点（fallback_to）不占槽位、不要求声明在 extensions——
                    // 单实现基数不允许在本槽追加声明。它们作为可选插件参与接入等待：
                    // 拼错的名字会在 wait_for 超时日志里现形，而不是静默从链上消失。
                    for fb in &ext.fallback_to {
                        out.entry(fb.clone()).or_insert(false);
                    }
                }
            }
        }
        out
    }

    /// 启动期校验：把所有问题一次性报出来，而不是改一个报一个。
    pub fn validate(&self) -> Result<()> {
        let mut errs: Vec<String> = vec![];
        if self.manifest_version != MANIFEST_VERSION {
            errs.push(format!("manifest_version must be {MANIFEST_VERSION}, got {}", self.manifest_version));
        }
        if self.protocol_version != PROTOCOL_VERSION {
            errs.push(format!("protocol_version must be {PROTOCOL_VERSION}, got {}", self.protocol_version));
        }
        if self.limits.total_steps == 0 {
            errs.push("limits.total_steps must be at least 1".to_string());
        }
        if self.limits.parallel_tools == 0 {
            errs.push("limits.parallel_tools must be at least 1".to_string());
        }
        if self.limits.max_cost_usd_per_run < 0.0 {
            errs.push("limits.max_cost_usd_per_run must not be negative".to_string());
        }
        for (name, p) in &self.profiles {
            if name.trim().is_empty() {
                errs.push("profile name must not be empty".to_string());
            }
            if p.max_steps == 0 {
                errs.push(format!("profiles.{name}.max_steps must be at least 1"));
            }
            if let Some(schema) = &p.output_schema {
                if !schema.is_object() {
                    errs.push(format!("profiles.{name}.output_schema must be a JSON object"));
                }
            }
            if let Some(mp) = &p.model_params {
                if let Some(top_p) = mp.top_p {
                    if !(0.0..=1.0).contains(&top_p) {
                        errs.push(format!("profiles.{name}.model_params.top_p must be between 0 and 1"));
                    }
                }
            }
            if let Some(pricing) = &p.pricing {
                if pricing.input_per_1k < 0.0 || pricing.output_per_1k < 0.0 || pricing.cached_input_per_1k < 0.0 {
                    errs.push(format!("profiles.{name}.pricing values must not be negative"));
                }
            }
            for r in &p.roles {
                if !self.roles.contains_key(r) {
                    errs.push(format!("profiles.{name} references unknown role '{r}'"));
                }
            }
            if let Some(ev) = &p.eval {
                if ev.expect.trim().is_empty() {
                    errs.push(format!("profiles.{name}.eval.expect must not be empty"));
                }
                if !self.resolve("evals").enabled {
                    errs.push(format!("profiles.{name}.eval requires the evals slot to be enabled"));
                }
            }
            if let Some(model) = &p.llm {
                let declared = self.layers.get("capability").and_then(|m| m.get("llm"))
                    .map(|cfg| cfg.extensions.iter().any(|e| e.model.as_deref() == Some(model.as_str())))
                    .unwrap_or(false);
                if model != "builtin" && !declared {
                    errs.push(format!("profiles.{name}.llm references undeclared model '{model}'"));
                }
            }
            if let Some(review) = &p.review {
                if self.profile(&review.critic).is_none() {
                    errs.push(format!("profiles.{name}.review.critic references unknown profile '{}'", review.critic));
                }
                if review.max_revisions == 0 {
                    errs.push(format!("profiles.{name}.review.max_revisions must be at least 1"));
                }
            }
        }
        for (name, def) in &self.roles {
            for (verb, list) in [("allow", &def.allow), ("ask", &def.ask), ("deny", &def.deny)] {
                for entry in list {
                    if entry.trim().is_empty() {
                        errs.push(format!("roles.{name}.{verb} contains an empty entry"));
                    }
                }
            }
        }
        for (layer, modules) in &self.layers {
            if !slots::LAYERS.contains(&layer.as_str()) {
                errs.push(format!("unknown layer '{layer}' (known: {})", slots::LAYERS.join(", ")));
                continue;
            }
            for (name, cfg) in modules {
                let Some(def) = slots::find(name).filter(|d| d.layer == layer.as_str()) else {
                    errs.push(format!("unknown module '{layer}.{name}'"));
                    continue;
                };
                if let Some(b) = &cfg.builtin {
                    if !def.builtins.contains(&b.as_str()) {
                        errs.push(format!(
                            "{layer}.{name}: unknown builtin '{b}' (available: {})",
                            def.builtins.join(", ")
                        ));
                    }
                }
                if name == "tools" && cfg.builtin.as_deref() == Some("mcp") {
                    match &cfg.config {
                        Some(cfgv) => {
                            let command = cfgv.get("command").and_then(serde_json::Value::as_str).filter(|c| !c.trim().is_empty());
                            let url = cfgv.get("url").and_then(serde_json::Value::as_str).filter(|u| !u.trim().is_empty());
                            match (command.is_some(), url.is_some()) {
                                (true, true) => errs.push(format!(
                                    "{layer}.{name}: config.command (stdio) and config.url (HTTP) are mutually exclusive"
                                )),
                                (false, false) => errs.push(format!(
                                    "{layer}.{name}: builtin 'mcp' requires config.command or config.url"
                                )),
                                _ => {}
                            }
                            if let Some(u) = url {
                                match crate::engine::mcp_http::HttpEndpoint::parse(u) {
                                    Err(e) => errs.push(format!("{layer}.{name}: {e}")),
                                    Ok(ep) if !ep.is_loopback() => {
                                        let has_auth = cfgv
                                            .get("bearer_token_env")
                                            .and_then(serde_json::Value::as_str)
                                            .is_some_and(|s| !s.trim().is_empty())
                                            || cfgv
                                                .get("headers")
                                                .and_then(serde_json::Value::as_object)
                                                .is_some_and(|h| {
                                                    h.iter().any(|(k, v)| {
                                                        k.eq_ignore_ascii_case("authorization")
                                                            && v.as_str().is_some_and(|s| !s.trim().is_empty())
                                                    })
                                                });
                                        if !ep.tls {
                                            errs.push(format!(
                                                "{layer}.{name}: non-loopback MCP url requires https://"
                                            ));
                                        }
                                        if !has_auth {
                                            errs.push(format!(
                                                "{layer}.{name}: non-loopback MCP url requires bearer_token_env or an Authorization header"
                                            ));
                                        }
                                    }
                                    Ok(_) => {}
                                }
                            }
                            if let Some(h) = cfgv.get("headers") {
                                match h.as_object() {
                                    None => errs.push(format!("{layer}.{name}: config.headers must be an object")),
                                    Some(map) => {
                                        for (k, v) in map {
                                            if v.as_str().is_none() {
                                                errs.push(format!("{layer}.{name}: config.headers.{k} must be a string"));
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(args) = cfgv.get("args") {
                                if !args.is_array() {
                                    errs.push(format!("{layer}.{name}: config.args must be an array of strings"));
                                } else if args.as_array().unwrap().iter().any(|a| !a.is_string()) {
                                    errs.push(format!("{layer}.{name}: config.args elements must all be strings"));
                                }
                            }
                            if let Some(effects) = cfgv.get("side_effects") {
                                if !effects.is_object() {
                                    errs.push(format!("{layer}.{name}: config.side_effects must be an object"));
                                } else if let Some(map) = effects.as_object() {
                                    for (tool, effect) in map {
                                        if !matches!(effect.as_str(), Some("read" | "write" | "dangerous")) {
                                            errs.push(format!("{layer}.{name}: side_effects.{tool} must be read/write/dangerous"));
                                        }
                                    }
                                }
                            }
                            if let Some(default) = cfgv.get("default_side_effect").and_then(serde_json::Value::as_str) {
                                if !matches!(default, "read" | "write" | "dangerous") {
                                    errs.push(format!("{layer}.{name}: config.default_side_effect must be read/write/dangerous"));
                                }
                            }
                        }
                        None => errs.push(format!("{layer}.{name}: builtin 'mcp' requires a config table")),
                    }
                }
                if name == "guardrails" && cfg.builtin.as_deref().unwrap_or("rules") == "rules" {
                    if let Some(cfgv) = &cfg.config {
                        if let Err(e) = crate::defaults::RulesGuardrail::from_config(cfgv) {
                            errs.push(format!("{layer}.{name}: {e}"));
                        }
                    }
                }
                if name == "sandbox" {
                    if let Some(cfgv) = &cfg.config {
                        if !cfgv.is_object() {
                            errs.push(format!("{layer}.{name}: config must be an object"));
                        } else if let Some(w) = cfgv.get("workdir") {
                            if !w.is_string() || w.as_str().unwrap_or("").trim().is_empty() {
                                errs.push(format!("{layer}.{name}: config.workdir must be a non-empty string"));
                            }
                        }
                    }
                }
                if let Some(sum) = &cfg.summarizer {
                    if name != "context" {
                        errs.push(format!("{layer}.{name}: 'summarizer' is a context-slot option"));
                    } else if sum != "echo" && sum != "llm" {
                        errs.push(format!("{layer}.{name}: unknown summarizer '{sum}' (available: echo, llm)"));
                    }
                }
                if !cfg.enabled && !def.optional {
                    errs.push(format!("{layer}.{name} is required and cannot be disabled"));
                }
                if cfg.extensions.is_empty() {
                    continue;
                }
                if !cfg.enabled {
                    errs.push(format!("{layer}.{name} has extensions but is disabled"));
                }
                if !def.wired {
                    errs.push(format!(
                        "{layer}.{name}: extensions are not supported for this slot — configure a builtin instead (available: {})",
                        def.builtins.join("/")
                    ));
                }
                // 单实现槽位：不带 model 标签的扩展最多一个（llm 的命名模型不占基数）。
                let named_models: Vec<&String> = cfg.extensions.iter().filter_map(|e| e.model.as_ref()).collect();
                let unnamed = cfg.extensions.len() - named_models.len();
                if def.cardinality == Cardinality::Single && unnamed > 1 {
                    errs.push(format!("{layer}.{name} is a single-implementation slot, got {unnamed} unnamed extensions"));
                }
                if name == "llm" {
                    let mut seen_models = std::collections::BTreeSet::new();
                    for m in &named_models {
                        if !seen_models.insert(m.as_str()) {
                            errs.push(format!("{layer}.{name}: model '{m}' declared twice"));
                        }
                        // 保留名："builtin" 在 llm_for 里短路到内置 echo——
                        // 声明成扩展标签只会得到一个永远选不中的静默死配置。
                        if *m == "builtin" {
                            errs.push(format!("{layer}.{name}: model 'builtin' is reserved (it always routes to the builtin echo model; use another label)"));
                        }
                    }
                } else if !named_models.is_empty() {
                    errs.push(format!("{layer}.{name}: 'model' is an llm-slot option"));
                }
                let mut seen = BTreeSet::new();
                for ext in &cfg.extensions {
                    if ext.plugin.trim().is_empty() {
                        errs.push(format!("{layer}.{name}: plugin name must not be empty"));
                    }
                    if !def.modes.contains(&ext.mode) {
                        errs.push(format!("{layer}.{name}: mode {:?} is not allowed (allowed: {:?})", ext.mode, def.modes));
                    }
                    if !seen.insert(ext.plugin.clone()) {
                        errs.push(format!("{layer}.{name}: plugin '{}' registered twice", ext.plugin));
                    }
                    // fallback_to 的插件不占槽位（单实现基数不允许在本槽追加声明），
                    // 校验不要求它们出现在 extensions：握手按 in_fallback_chain 放行，
                    // declared_plugins() 把它们列为可选插件参与接入等待——拼错的名字
                    // 会在 wait_for 超时日志里现形，而不是静默从降级链上消失。
                }
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(AgentError::Manifest(errs.join("\n  - ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"{"manifest_version":1,"protocol_version":1,"layers":{LAYERS}}"#;

    fn with(layers: &str) -> Result<()> {
        Manifest::parse(&BASE.replace("{LAYERS}", layers))?.validate()
    }

    #[test]
    fn empty_layers_is_valid() {
        assert!(with("{}").is_ok());
    }

    #[test]
    fn replace_on_llm_is_valid() {
        let l = r#"{"capability":{"llm":{"extensions":[{"plugin":"p","mode":"replace"}]}}}"#;
        assert!(with(l).is_ok());
    }

    #[test]
    fn replace_on_multi_slot_is_rejected() {
        let l = r#"{"capability":{"tools":{"extensions":[{"plugin":"p","mode":"replace"}]}}}"#;
        assert!(with(l).unwrap_err().to_string().contains("not allowed"));
    }

    #[test]
    fn two_extensions_on_single_slot_is_rejected() {
        let l = r#"{"capability":{"llm":{"extensions":[{"plugin":"a","mode":"replace"},{"plugin":"b","mode":"replace"}]}}}"#;
        assert!(with(l).unwrap_err().to_string().contains("single-implementation"));
    }

    #[test]
    fn extension_on_every_wired_slot_is_accepted() {
        // 11 个槽位扩展全部接通(含 state_store 检查点转发);wired 校验分支保留为防御。
        assert!(!crate::slots::SLOTS.iter().any(|d| !d.wired), "存在 wired=false 的槽位而校验分支仍存活——新增槽位请同步接通或更新本测试");
        // 除 state_store 外全部槽位的扩展声明都应通过校验(接通语义与校验对齐)。
        let l = r#"{
            "capability": {
                "llm": {"extensions":[{"plugin":"p","mode":"replace"}]},
                "tools": {"extensions":[{"plugin":"p","mode":"add"}]},
                "context": {"extensions":[{"plugin":"p","mode":"replace"}]},
                "memory": {"extensions":[{"plugin":"p","mode":"replace"}]},
                "planner": {"extensions":[{"plugin":"p","mode":"replace"}]}
            },
            "policy": {
                "permission": {"extensions":[{"plugin":"p","mode":"replace"}]},
                "hooks": {"extensions":[{"plugin":"p","mode":"intercept"}]},
                "tracer": {"extensions":[{"plugin":"p","mode":"replace"}]},
                "evals": {"extensions":[{"plugin":"p","mode":"replace"}]}
            },
            "foundation": {
                "sandbox": {"extensions":[{"plugin":"p","mode":"replace"}]},
                "state_store": {"extensions":[{"plugin":"p","mode":"replace"}]}
            }
        }"#;
        assert!(with(l).is_ok());
    }

    #[test]
    fn mcp_builtin_requires_config_and_valid_effects() {
        let missing = r#"{"capability":{"tools":{"builtin":"mcp"}}}"#;
        let msg = with(missing).unwrap_err().to_string();
        assert!(msg.contains("builtin 'mcp' requires a config table"), "{msg}");

        let ok = r#"{"capability":{"tools":{"builtin":"mcp","config":{
            "command":"npx","args":["-y","server"],
            "default_side_effect":"write","side_effects":{"search":"read"}
        }}}}"#;
        assert!(with(ok).is_ok());

        let bad = r#"{"capability":{"tools":{"builtin":"mcp","config":{
            "command":"npx","side_effects":{"search":"nope"}
        }}}}"#;
        let msg = with(bad).unwrap_err().to_string();
        assert!(msg.contains("side_effects.search must be read/write/dangerous"), "{msg}");
    }

    #[test]
    fn guardrails_config_is_validated() {
        let bad_stage = r#"{"policy":{"guardrails":{"config":{"stages":["nope"]}}}}"#;
        let msg = with(bad_stage).unwrap_err().to_string();
        assert!(msg.contains("unknown guardrail stage"), "{msg}");

        let bad_limit = r#"{"policy":{"guardrails":{"config":{"max_input_chars":0}}}}"#;
        let msg = with(bad_limit).unwrap_err().to_string();
        assert!(msg.contains("must be > 0"), "{msg}");

        let ok = r#"{"policy":{"guardrails":{"config":{"deny_substrings":["secret"],"max_input_chars":1000}}}}"#;
        assert!(with(ok).is_ok());
        let no_config = r#"{"policy":{"guardrails":{}}}"#;
        assert!(with(no_config).is_ok(), "guardrails 可选且无配置时零开销");
    }

    #[test]
    fn fallback_chain_node_needs_no_extension_declaration() {
        // 降级链节点不占单实现槽位，也不要求声明在任何槽位的 extensions——
        // 文档示例（openai → anthropic → ollama-local）本就无法满足"声明过"这条校验，
        // 旧校验误嵌在重复注册分支里才让矛盾没暴露。现在：合法，且参与接入等待。
        let l = r#"{"capability":{"llm":{"extensions":[{"plugin":"p","mode":"replace","required":true,"fallback_to":["q","r"]}]}}}"#;
        assert!(with(l).is_ok());
        let m = Manifest::parse(&BASE.replace("{LAYERS}", l)).unwrap();
        let plugins = m.declared_plugins();
        assert!(*plugins.get("p").expect("main plugin in declared_plugins"), "主插件必选");
        assert!(!*plugins.get("q").expect("chain node in declared_plugins"), "链上插件是可选的");
        assert!(plugins.contains_key("r"));
    }

    #[test]
    fn duplicate_extension_on_single_slot_is_still_rejected() {
        // 链上插件不占基数，但真正的重复注册仍然报错。
        let l = r#"{"capability":{"llm":{"extensions":[{"plugin":"p","mode":"replace"},{"plugin":"p","mode":"replace"}]}}}"#;
        assert!(with(l).unwrap_err().to_string().contains("registered twice"));
    }

    #[test]
    fn unknown_module_and_required_disable_are_reported_together() {
        let l = r#"{"capability":{"nope":{},"llm":{"enabled":false}}}"#;
        let msg = with(l).unwrap_err().to_string();
        assert!(msg.contains("unknown module"));
        assert!(msg.contains("cannot be disabled"));
    }

    #[test]
    fn old_layer_names_are_rejected() {
        let msg = with(r#"{"cross_cutting":{"hooks":{}}}"#).unwrap_err().to_string();
        assert!(msg.contains("unknown layer"), "{msg}");
    }

    #[test]
    fn profiles_and_limits_are_parsed_and_checked() {
        let m = Manifest::parse(
            r#"{"manifest_version":1,"protocol_version":1,
                "limits":{"total_steps":5,"max_depth":2},
                "profiles":{"worker":{"tools":[],"max_steps":3,"system_prompt":"be brief"}}}"#,
        )
        .unwrap();
        m.validate().unwrap();
        assert_eq!(m.limits.total_steps, 5);
        assert_eq!(m.profile("worker").unwrap().tools, Some(vec![]));
        assert_eq!(m.profile("default").unwrap().max_steps, 8);
        assert!(m.profile("nope").is_none());

        let bad = Manifest::parse(r#"{"manifest_version":1,"protocol_version":1,"profiles":{"p":{"max_steps":0}}}"#).unwrap();
        assert!(bad.validate().unwrap_err().to_string().contains("max_steps"));
    }

    #[test]
    fn unknown_field_is_rejected() {
        assert!(Manifest::parse(r#"{"manifest_version":1,"protocol_version":1,"oops":1}"#).is_err());
    }

    // ---- TOML 格式 ----

    #[test]
    fn toml_minimal_is_valid() {
        let m = Manifest::parse_toml("manifest_version = 1\nprotocol_version = 1\n").unwrap();
        m.validate().unwrap();
        assert_eq!(m.profile("default").unwrap().max_steps, 8);
    }

    #[test]
    fn toml_full_is_valid_and_checked() {
        let text = r#"
manifest_version = 1
protocol_version = 1

[limits]
total_steps = 5
max_depth = 2

[roles.operator]
allow = ["read", "write"]
ask = ["dangerous"]

[profiles.worker]
max_steps = 3
roles = ["operator"]

[profiles.critic]
system_prompt = "be strict"

[profiles.worker.review]
critic = "critic"

[[layers.capability.llm.extensions]]
plugin = "p"
mode = "replace"
required = true

[layers.policy.permission]
builtin = "rbac"
"#;
        let m = Manifest::parse_toml(text).unwrap();
        m.validate().unwrap();
        assert_eq!(m.limits.total_steps, 5);
        assert_eq!(m.profile("worker").unwrap().max_steps, 3);
        assert_eq!(m.roles["operator"].ask, vec!["dangerous"]);
        let ext = &m.layers["capability"]["llm"].extensions[0];
        assert_eq!(ext.plugin, "p");
        assert_eq!(ext.mode, Mode::Replace);
        assert!(ext.required);
        assert_eq!(m.resolve("permission").builtin, "rbac");
    }

    #[test]
    fn toml_rejects_unknown_module_and_bad_builtin() {
        let text = r#"
manifest_version = 1
protocol_version = 1

[[layers.capability.llm.extensions]]
plugin = "p"
mode = "replace"

[layers.capability.nope]
enabled = true

[layers.policy.permission]
builtin = "no_such_builtin"
"#;
        let msg = Manifest::parse_toml(text).unwrap().validate().unwrap_err().to_string();
        assert!(msg.contains("unknown module"), "{msg}");
        assert!(msg.contains("unknown builtin"), "{msg}");
    }

    #[test]
    fn parse_any_sniffs_json_vs_toml() {
        assert!(Manifest::parse_any(r#"{"manifest_version":1,"protocol_version":1}"#).is_ok());
        assert!(Manifest::parse_any("manifest_version = 1\nprotocol_version = 1\n").is_ok());
        assert!(Manifest::parse_any("manifest_version = 1\n").is_err()); // 缺 protocol_version
    }

    #[test]
    fn load_dispatches_by_extension() {
        let dir = std::env::temp_dir().join(format!("manifest-fmt-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml_path = dir.join("m.toml");
        std::fs::write(&toml_path, "manifest_version = 1\nprotocol_version = 1\n").unwrap();
        assert!(Manifest::load(&toml_path).is_ok());
        // TOML 内容 + .json 扩展名:按扩展名走 JSON 解析,应失败
        let json_path = dir.join("m.json");
        std::fs::write(&json_path, "manifest_version = 1\nprotocol_version = 1\n").unwrap();
        assert!(Manifest::load(&json_path).is_err());
        // 无扩展名:嗅探为 TOML
        let bare_path = dir.join("m");
        std::fs::write(&bare_path, "manifest_version = 1\nprotocol_version = 1\n").unwrap();
        assert!(Manifest::load(&bare_path).is_ok());
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn sandbox_config_workdir_validation() {
        let ok = r#"{"manifest_version":1,"protocol_version":1,
            "layers":{"foundation":{"sandbox":{"builtin":"local","config":{"workdir":"/tmp/ws"}}}}}"#;
        Manifest::parse(ok).unwrap().validate().unwrap();

        for bad in [
            r#"{"manifest_version":1,"protocol_version":1,
                "layers":{"foundation":{"sandbox":{"builtin":"local","config":{"workdir":42}}}}}"#,
            r#"{"manifest_version":1,"protocol_version":1,
                "layers":{"foundation":{"sandbox":{"builtin":"local","config":{"workdir":"  "}}}}}"#,
            r#"{"manifest_version":1,"protocol_version":1,
                "layers":{"foundation":{"sandbox":{"builtin":"local","config":"nope"}}}}"#,
        ] {
            let err = Manifest::parse(bad).unwrap().validate().unwrap_err();
            assert!(
                err.to_string().contains("foundation.sandbox: config"),
                "应报 sandbox config 校验错: {err}"
            );
        }
    }

    #[test]
    fn pipeline_metrics_port_parses() {
        let with = r#"{"manifest_version":1,"protocol_version":1,
            "pipeline":{"listen":"127.0.0.1:7878","metrics_port":9091}}"#;
        assert_eq!(Manifest::parse(with).unwrap().pipeline.metrics_port, Some(9091));
        let without = r#"{"manifest_version":1,"protocol_version":1}"#;
        assert_eq!(Manifest::parse(without).unwrap().pipeline.metrics_port, None);
    }

}
