//! Skills 渐进式披露（《深入理解 AI Agent》§2.5）。
//!
//! 三层结构：
//! 1. 元数据（name + description）常驻 system prompt 目录——description 写成路由条件
//! 2. 核心流程（SKILL.md 正文）按需加载——模型调 skill_load 工具触发
//! 3. 细则（引用的子文档）由模型按需用 file_read 深入
//!
//! Cursor 实测按需加载使 MCP 工具相关任务 token 消耗减少 46.9%。

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

/// SKILL.md 的 frontmatter 元数据。
#[derive(Debug, Clone, Deserialize)]
pub struct SkillMeta {
    pub name: String,
    /// 路由条件（"何时该用我"比"我能做什么"重要得多）。
    pub description: String,
    /// 可选：版本。
    #[serde(default)]
    pub version: Option<String>,
}

/// 一个已发现的 Skill。
pub struct Skill {
    pub meta: SkillMeta,
    /// SKILL.md 的完整路径。
    pub path: PathBuf,
    /// 正文（首次加载后缓存）。
    pub body: Option<String>,
}

/// Skill 注册表：管理所有已发现的 Skill，提供目录生成与按需加载。
pub struct SkillRegistry {
    skills: BTreeMap<String, Skill>,
}

impl SkillRegistry {
    /// 扫描目录下所有 SKILL.md 并解析 frontmatter。
    pub fn scan(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        let mut skills = BTreeMap::new();
        if !dir.exists() {
            return Ok(SkillRegistry { skills });
        }
        Self::scan_dir(&dir, &mut skills)?;
        eprintln!("[skills] discovered {} skill(s) from {}", skills.len(), dir.display());
        Ok(SkillRegistry { skills })
    }

    fn scan_dir(dir: &PathBuf, skills: &mut BTreeMap<String, Skill>) -> Result<()> {
        for entry in std::fs::read_dir(dir).map_err(|e| AgentError::Manifest(format!("cannot read {}: {e}", dir.display())))? {
            let entry = entry.map_err(|e| AgentError::Manifest(e.to_string()))?;
            let path = entry.path();
            if path.is_dir() {
                Self::scan_dir(&path, skills)?;
            } else if path.file_name().map(|n| n == "SKILL.md").unwrap_or(false) {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    if let Some(meta) = parse_frontmatter(&content) {
                        skills.insert(meta.name.clone(), Skill { meta, path, body: None });
                    }
                }
            }
        }
        Ok(())
    }

    /// 生成目录块（常驻 system prompt）：每个 skill 的 name + description 索引。
    /// Description 写成路由条件——"何时该用我"。
    pub fn catalog(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let mut text = String::from("## Available Skills\n");
        text.push_str("Load a skill with the `skill_load` tool when its condition matches your task.\n\n");
        for skill in self.skills.values() {
            text.push_str(&format!("- **{}**: {}\n", skill.meta.name, skill.meta.description));
        }
        Some(text)
    }

    /// 加载 Skill 正文（首次加载后缓存）。
    pub fn load(&mut self, name: &str) -> Result<String> {
        let skill = self
            .skills
            .get_mut(name)
            .ok_or_else(|| AgentError::Tool(format!("unknown skill '{name}'")))?;
        if skill.body.is_none() {
            let content = std::fs::read_to_string(&skill.path)
                .map_err(|e| AgentError::Tool(format!("cannot read skill '{name}': {e}")))?;
            // 去掉 frontmatter，只保留正文
            let body = strip_frontmatter(&content);
            skill.body = Some(body);
        }
        Ok(skill.body.clone().unwrap_or_default())
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }
}

/// 解析 SKILL.md 的 YAML frontmatter（--- 分隔块）。
fn parse_frontmatter(content: &str) -> Option<SkillMeta> {
    let text = content.trim();
    if !text.starts_with("---") {
        return None;
    }
    let end = text[3..].find("---")? + 3;
    let yaml = &text[3..end];
    // 简单的 key: value 解析（避免引入 yaml 依赖）
    let mut name = String::new();
    let mut description = String::new();
    for line in yaml.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("name:") {
            name = v.trim().trim_matches('"').to_string();
        } else if let Some(v) = line.strip_prefix("description:") {
            description = v.trim().trim_matches('"').to_string();
        }
    }
    if name.is_empty() || description.is_empty() {
        return None;
    }
    Some(SkillMeta { name, description, version: None })
}

fn strip_frontmatter(content: &str) -> String {
    let text = content.trim();
    if let Some(rest) = text.strip_prefix("---") {
        if let Some(end) = rest.find("---") {
            return rest[end + 3..].trim().to_string();
        }
    }
    text.to_string()
}

// ---------------------------------------------------------------- skill_load 工具

pub struct SkillLoadTool {
    pub registry: std::sync::Arc<std::sync::Mutex<SkillRegistry>>,
}

impl Tool for SkillLoadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill_load".into(),
            description: "Load the full content of a skill. Check the Available Skills catalog in the system prompt to decide which skill matches your task, then load it here.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The skill name from the catalog" }
                },
                "required": ["name"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 3000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        let mut reg = self
            .registry
            .lock()
            .map_err(|_| AgentError::Tool("skill registry poisoned".into()))?;
        match reg.load(name) {
            Ok(body) => Ok(ToolResult::ok(body)),
            Err(e) => Ok(ToolResult::error(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_strip_frontmatter() {
        let content = "---\nname: deploy\ndescription: Use when deploying to production. Do not use for local dev.\n---\n\n# Deploy Skill\n\nStep 1: Run tests.\nStep 2: Build.";
        let meta = parse_frontmatter(content).unwrap();
        assert_eq!(meta.name, "deploy");
        assert!(meta.description.contains("production"));
        let body = strip_frontmatter(content);
        assert!(body.contains("# Deploy Skill"));
        assert!(!body.contains("name: deploy"));
    }

    #[test]
    fn catalog_formats_names_and_descriptions() {
        let dir = std::env::temp_dir().join(format!("skills-{}", std::process::id()));
        let sub = dir.join("deploy");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            sub.join("SKILL.md"),
            "---\nname: deploy\ndescription: Use when deploying to prod\n---\n\nDeploy steps here.",
        )
        .unwrap();

        let reg = SkillRegistry::scan(&dir).unwrap();
        assert_eq!(reg.len(), 1);
        let catalog = reg.catalog().unwrap();
        assert!(catalog.contains("**deploy**"));
        assert!(catalog.contains("skill_load"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
