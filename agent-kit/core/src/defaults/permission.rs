
use serde_json::Value;

use crate::contracts::model::{CallCtx, ToolSpec};
use crate::contracts::{Decision, PermissionPolicy, RoleDef, RoleTable, SideEffect};

/// 只读放行，写操作询问，危险操作拒绝（与角色无关的兜底策略）。
pub struct ReadOnlyPolicy;

impl PermissionPolicy for ReadOnlyPolicy {
    fn check(&self, _ctx: &CallCtx, spec: &ToolSpec, _args: &Value) -> Decision {
        match spec.side_effect {
            SideEffect::Read => Decision::Allow,
            SideEffect::Write => Decision::Ask(format!("tool '{}' wants to write", spec.name)),
            SideEffect::Dangerous => Decision::Deny(format!("tool '{}' is marked dangerous", spec.name)),
        }
    }
}

/// RBAC 策略（内置名 `rbac`）：主体经 [`CallCtx::roles`] 携带角色，按角色表解析。
///
/// 匹配特异性：显式工具名(3) > 副作用等级(2) > 通配 `*`(1)；
/// 多角色取最高特异性，同特异性取最严（deny > ask > allow）；没有任何规则命中默认拒绝。
pub struct RbacPolicy {
    roles: RoleTable,
}

impl RbacPolicy {
    pub fn new(roles: RoleTable) -> Self {
        RbacPolicy { roles }
    }

}

const SEV_ALLOW: u8 = 0;
const SEV_ASK: u8 = 1;
const SEV_DENY: u8 = 2;

fn specificity(entry: &str, spec: &ToolSpec) -> Option<u8> {
    if entry == "*" {
        Some(1)
    } else if entry == "read" || entry == "write" || entry == "dangerous" {
        let level = match spec.side_effect {
            SideEffect::Read => "read",
            SideEffect::Write => "write",
            SideEffect::Dangerous => "dangerous",
        };
        (entry == level).then_some(2)
    } else {
        (entry == spec.name).then_some(3)
    }
}

impl PermissionPolicy for RbacPolicy {
    fn check(&self, ctx: &CallCtx, spec: &ToolSpec, _args: &Value) -> Decision {
        let mut best: Option<(u8, u8, &str)> = None; // (特异性, 严格度, 清单条目)
        for role in &ctx.roles {
            let Some(def) = self.roles.get(role) else {
                continue; // 未知角色不贡献任何权限
            };
            for (severity, list) in [(SEV_ALLOW, &def.allow), (SEV_ASK, &def.ask), (SEV_DENY, &def.deny)] {
                for entry in list {
                    let Some(sp) = specificity(entry, spec) else { continue };
                    let take = match best {
                        None => true,
                        Some((bs, bv, _)) => sp > bs || (sp == bs && severity > bv),
                    };
                    if take {
                        best = Some((sp, severity, entry));
                    }
                }
            }
        }
        match best {
            Some((_, SEV_ALLOW, _)) => Decision::Allow,
            Some((_, SEV_ASK, e)) => Decision::Ask(format!("role(s) {:?} require approval for '{}' (rule {e:?})", ctx.roles, spec.name)),
            Some((_, _, e)) => Decision::Deny(format!("role(s) {:?} deny '{}' (rule {e:?})", ctx.roles, spec.name)),
            None => Decision::Deny(format!(
                "no permission rule matches '{}' for role(s) {:?} (default deny)",
                spec.name, ctx.roles
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::RoleDef;
    use serde_json::json;

    fn table() -> RoleTable {
        let mut t = RoleTable::new();
        t.insert("viewer".into(), RoleDef { allow: vec!["read".into()], deny: vec!["write".into(), "dangerous".into()], ask: vec![] });
        t.insert("operator".into(), RoleDef { allow: vec!["read".into(), "write".into()], ask: vec!["dangerous".into()], deny: vec![] });
        t.insert("admin".into(), RoleDef { allow: vec!["*".into()], ask: vec![], deny: vec![] });
        t.insert("auditor".into(), RoleDef { allow: vec![], ask: vec![], deny: vec!["drop_db".into()] });
        t
    }

    fn ctx(roles: &[&str]) -> CallCtx {
        CallCtx {
            session_id: "s".into(),
            run_id: "r".into(),
            call_id: "c".into(),
            trace_id: "t".into(),
            roles: roles.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn spec(name: &str, se: SideEffect) -> ToolSpec {
        ToolSpec { name: name.into(), description: String::new(), parameters: json!({}), side_effect: se, timeout_ms: 1000 }
    }

    fn rbac() -> RbacPolicy {
        RbacPolicy::new(table())
    }

    #[test]
    fn side_effect_levels_drive_basic_decisions() {
        let p = rbac();
        assert_eq!(p.check(&ctx(&["viewer"]), &spec("fetch", SideEffect::Read), &json!({})), Decision::Allow);
        assert!(matches!(p.check(&ctx(&["viewer"]), &spec("save", SideEffect::Write), &json!({})), Decision::Deny(_)));
        assert!(matches!(p.check(&ctx(&["operator"]), &spec("save", SideEffect::Write), &json!({})), Decision::Allow));
        assert!(matches!(p.check(&ctx(&["operator"]), &spec("nuke", SideEffect::Dangerous), &json!({})), Decision::Ask(_)));
        assert_eq!(p.check(&ctx(&["admin"]), &spec("anything", SideEffect::Dangerous), &json!({})), Decision::Allow);
    }

    #[test]
    fn explicit_tool_name_beats_side_effect_and_wildcard() {
        let p = rbac();
        // auditor 只显式拒绝 drop_db（特异性 3），其余全靠默认拒绝
        assert!(matches!(p.check(&ctx(&["auditor"]), &spec("drop_db", SideEffect::Write), &json!({})), Decision::Deny(_)));
        // admin 的 "*" 允许一切，但与 auditor 合并时 drop_db 的显式拒绝更特异
        let admin_auditor = p.check(&ctx(&["admin", "auditor"]), &spec("drop_db", SideEffect::Write), &json!({}));
        assert!(matches!(admin_auditor, Decision::Deny(_)), "显式拒绝胜过通配允许");
        let other = p.check(&ctx(&["admin", "auditor"]), &spec("fetch", SideEffect::Read), &json!({}));
        assert_eq!(other, Decision::Allow, "未显式拒绝的工具仍由 admin 的通配放行");
    }

    #[test]
    fn same_specificity_takes_the_stricter_verb() {
        let mut t = table();
        // 两个角色都对 write 有副作用级规则：一个 allow、一个 deny
        let mut wide = RoleDef::default();
        wide.allow = vec!["write".into()];
        t.insert("wide".into(), wide);
        let p = RbacPolicy::new(t);
        assert!(matches!(p.check(&ctx(&["operator", "wide"]), &spec("save", SideEffect::Write), &json!({})), Decision::Allow));
        // viewer 的 deny(write) 与 operator 的 allow(write) 同特异性 → deny
        assert!(matches!(p.check(&ctx(&["viewer", "operator"]), &spec("save", SideEffect::Write), &json!({})), Decision::Deny(_)));
    }

    #[test]
    fn unknown_roles_and_no_rules_default_to_deny() {
        let p = rbac();
        assert!(matches!(p.check(&ctx(&["ghost"]), &spec("fetch", SideEffect::Read), &json!({})), Decision::Deny(_)));
        assert!(matches!(p.check(&ctx(&[]), &spec("fetch", SideEffect::Read), &json!({})), Decision::Deny(_)));
    }

    #[test]
    fn read_only_policy_stays_level_based() {
        assert_eq!(ReadOnlyPolicy.check(&ctx(&[]), &spec("x", SideEffect::Read), &json!({})), Decision::Allow);
        assert!(matches!(ReadOnlyPolicy.check(&ctx(&[]), &spec("x", SideEffect::Write), &json!({})), Decision::Ask(_)));
    }
}
