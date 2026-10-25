use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::contracts::model::{CallCtx, ToolSpec};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// 需要人工确认。
    Ask(String),
    Deny(String),
}

/// 一条角色规则：allow / ask / deny 三个清单。
///
/// 清单条目为（按匹配优先级从高到低）：
/// 1. 显式工具名（如 `"save_note"`）
/// 2. 副作用等级关键字：`"read"` / `"write"` / `"dangerous"`
/// 3. 通配 `"*"`（匹配一切工具）
///
/// 关键字视为保留字：名为 `read` 的工具会被按副作用等级解释。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleDef {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// 角色表：角色名 -> 规则。来自 manifest 的顶层 `roles`。
pub type RoleTable = BTreeMap<String, RoleDef>;

/// 权限规则。规则的内容由实现决定，执行点在引擎的 guard 里：调用前必须检查，拒绝必须生效。
///
/// RBAC 语义：主体经 [`CallCtx::roles`] 携带角色，实现按角色表解析出 Allow/Ask/Deny；
/// 内置实现见 `defaults::permission::RbacPolicy`。
pub trait PermissionPolicy: Send + Sync {
    fn check(&self, ctx: &CallCtx, spec: &ToolSpec, args: &Value) -> Decision;
}
