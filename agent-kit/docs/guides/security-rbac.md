# 安全与权限指南(RBAC)

> 引擎是第一道闸，不是唯一一道——业务系统自己的校验不能省。本文按一次工具调用从模型决定到结果回填的完整代码路径，讲清角色怎么来、裁决怎么做、审批怎么挂起恢复、被拒工具怎么消失。
>
> 源码锚点:`core/src/contracts/permission.rs`(角色表/裁决规则)、`core/src/engine/guard.rs`(authorize/Budget)、`core/src/engine/run_loop.rs`(precheck/指派/传播/隐藏)、`core/src/defaults/permission.rs`(RbacPolicy)。

## 全链路总览:一次工具调用的权限之旅

```
模型返回 tool_calls: [{name: "save_note", id: "c1"}]
        │
        ▼
① run_tool_batch → precheck(rt, state, call, ctx)        run_loop.rs
        │
        ▼
② profile 白名单    guard::tool_allowed(profile, name)   不在白名单 → 错误结果(不执行)
        │
        ▼
③ guard::authorize(policy, ctx, spec, args, approved)    guard.rs
   │  ctx.roles 是裁决输入;policy 是 RbacPolicy 或 ReadOnlyPolicy
   │  ├─ RbacPolicy.check(ctx, spec, args):
   │  │    遍历 ctx.roles 的每个角色 → 角色表的 allow/ask/deny 三清单
   │  │    每条目按特异性匹配(见下) → 取最高特异性;同级取最严 deny>ask>allow
   │  │    无任何规则命中 → Decision::Deny("no permission rule matches... default deny")
   │  └─ 映射:Allow→Run / Ask→Ask / Deny→Deny
   ├─ Verdict::Run    → 继续
   ├─ Verdict::Deny   → ToolResult::error("denied: …")(运行不中断,模型可读原因)
   └─ Verdict::Ask    ──▶ ④
        │
        ▼
④ Ask 处理                                              run_loop.rs precheck
   ├─ state.depth > 0(子运行) → 直接拒绝("child runs cannot wait for approval")
   ├─ 已批准恢复(approved_call == call.id)→ 视为 Run      ← resume 后跳过询问
   ├─ frontend.approve(req):
   │    ├─ Granted → Run
   │    ├─ Denied  → error("not approved: …")
   │    └─ Pending(控制连接) → ⑤ 挂起
        │
        ▼
⑤ 挂起   Batch::Suspended{..} → 保存检查点(roles/todos 一并保存)
   │     publish RunSuspended;生成一次性 resume_token = "run_id:nonce"
   │     控制连接返回 {status:"suspended", resume_token, suspended_reason}
   ▼
⑥ 入口决定 kit.resume(token, approve)                     supervisor.rs handle_resume
   ├─ 令牌校验:run 存在?状态是 Suspended?nonce 匹配?     (用后 nonce 失效 → 重放无效)
   ├─ approve=true  → state.approved_call = Some(call_id) → drive → precheck 命中"已批准"→ 执行
   └─ approve=false → 历史追加 "not approved by user" 消息;游标+1(该调用以拒绝收场)→ 继续
        │
        ▼
⑦ 结果回填   append_results → maybe_spill(溢盘) → 历史 → 回到模型
```

## 角色从哪里来:双通道指派 + 运行树传播

`run_loop.rs start()` 的解析(`RunRequest` 到 `state.roles`):

```rust
let (parent_run_id, depth, budget, inherited_roles) = match &req.parent {
    Some(p) => (…, p.depth, p.budget.clone(), p.roles.clone()),   // delegate 子运行继承父角色
    None    => (…, 0, 新预算, vec![]),
};
let mut roles = inherited_roles;
for r in req.roles.iter()                          // 入口在 run 请求里声明的角色
    .chain(rt.profile(&profile_name)?.roles.iter()) // profile 指派的角色
{
    if !roles.contains(r) { roles.push(r.clone()); }  // 并集、去重、保序
}
```

- **profile.roles**(清单静态指派)+ **run 请求 roles**(入口动态声明)取并集——配置给能力基线，请求给运行时身份
- **delegate 传播**:`Parent { roles }` 携带父角色——admin 用户的子运行也是 admin;子 profile 可再叠加角色(收紧)，但不会反向泄漏给父
- **随检查点保存**(`state.roles` 是 RunState 字段)——挂起/崩溃恢复后角色不变

角色到达调用点:`ctx_of(state)` 把 `state.roles` 填进 `CallCtx.roles` → precheck 传给 authorize;同时 `RemoteTool` 把 roles 放进工具调用 payload(`json!({…, "roles": ctx.roles})`)——扩展侧可自行校验(纵深防御)。

## 裁决算法:特异性 + 最严优先(RbacPolicy.check)

每个角色表条目按三种方式匹配工具，特异性从高到低:

| 条目 | 特异性 | 匹配 |
|---|---|---|
| `"save_note"` 显式工具名 | 3 | `entry == spec.name` |
| `"read"/"write"/"dangerous"` 副作用等级 | 2 | `entry == 等级关键字 && spec.side_effect 对应` |
| `"*"` 通配 | 1 | 恒真 |

```rust
// defaults/permission.rs 核心循环(简化)
for role in &ctx.roles {
    let def = roles_table.get(role)?;                 // 未知角色不贡献任何权限
    for (severity, list) in [(ALLOW,&def.allow), (ASK,&def.ask), (DENY,&def.deny)] {
        for entry in list {
            let sp = specificity(entry, spec)?;       // 不匹配 → 跳过
            let take = match best { None=>true, Some((bs,bv,_)) => 
                sp > bs || (sp == bs && severity > bv) };   // 更特异,或同特异更严
            if take { best = Some((sp, severity, entry)); }
        }
    }
}
// best=None → Deny("default deny");否则按最高裁决的 severity 返回
```

三个语义要点:
- **无规则命中默认拒绝**(fail-safe)——空白角色表不是全放行而是全拒绝
- **同特异性取最严**:viewer 的 `deny:["write"]` 与 operator 的 `allow:["read","write"]` 在 write 上同为特异性 2 → deny 赢。这意味着"加角色只会收紧或维持,不会放松既有拒绝"(给审计用)
- **显式名压倒通配**:admin 的 `allow:["*"]` 救不了 auditor 的 `deny:["drop_db"]`(3 > 1)——危险工具的显式拒绝不可被通配放开

实测:单次裁决 326ns(viewer×write,命中 deny 规则);`agent-kit` 无内建同类,LangChain 无内建。

## 工具隐藏:被 Deny 的工具对模型不可见

`run_loop.rs specs_for()`——发给模型的工具清单在每次模型调用前组装:

```rust
fn specs_for(rt, profile, ctx) -> Vec<ToolSpec> {
    let mut specs = rt.tools.specs();
    specs.push(delegate_spec());
    specs.retain(|s| guard::tool_allowed(profile, &s.name));       // profile 白名单
    specs.retain(|s| !matches!(
        rt.policy.check(ctx, s, &Value::Null),                      // 用空参预判
        Decision::Deny(_)));                                        // 只隐藏 Deny;Ask 保留(执行时挂起)
    // 超过 20 个工具 → 索引模式(schema 置空)
    specs
}
```

"看不见即不可用":模型不会尝试调用必然被拒的工具(省一轮无效往返)，提示词里也不出现这些工具定义(省 token)。**注意边界**:隐藏按"空参数预判"——如果某工具的权限依赖参数(如路径白名单)，空参预判可能仍显示，执行时才被拒;这是当前设计的有意取舍(清单级预判不侵入工具实现)。

## 审批流的防重放与防重复执行

- **一次性令牌**:`resume_token = "run_id:nonce"`,resume 成功后 `state.suspended = None` → 同一 token 再来时"run is not suspended"报错(`resume_failed`)。测试 `bad_resume_tokens_are_rejected` 覆盖:垃圾串/错 nonce/不存在的 run/重放。
- **已完成的工具不重复执行**:检查点记录 `Cursor::RunTools { next }`——恢复从游标继续,前面已执行的工具结果在历史里,不会重跑。
- **幂等键**:`CallCtx.idempotency_key() = "run_id:call_id"` 随工具调用 payload 下发——有副作用的工具(如写库)用它去重;即使极端情况(恢复后重放历史)同一次调用也是同一键。测试 `remote_tools_receive_an_idempotency_key` 验证线上透传。

## 副作用分级与批次行为

| side_effect | 权限走向(默认策略下) | 执行批次 |
|---|---|---|
| `read` | Allow 直接执行 | 与其他只读工具并行(`parallel_tools` 上限) |
| `write` | Ask → 挂起审批 | **串行且作批次边界**(flush 在前的并行批次) |
| `dangerous` | Deny(read_only)/Ask(operator) | 同 write |

写类工具串行的原因:副作用顺序必须确定(审批顺序=执行顺序),并行会让"两个写谁先落库"不可预测。

## 沙箱与进程安全

- **沙箱覆盖 `run_command`(唯一的命令执行入口)**:`sandbox.builtin = "local"` 时注册内置 `run_command` 工具——命令经 `Sandbox::exec` 执行(超时强杀 `AGENT_KIT_SANDBOX_TIMEOUT_MS` + 输出上限 64KB,**非隔离**,仅限可信命令);`deny`(默认)**不注册**该工具,默认清单没有命令执行能力("看不见即不可用")。`run_command` side_effect=Dangerous:read_only 内置策略默认拒绝,RBAC 需显式 allow/ask。
- 覆盖面边界:命令执行(`run_command` 与 git 三件套)经沙箱路由(沙箱在位时;`deny`/未配置时 git 直接执行,受 RBAC/审批管控);文件三件套与 code_search 是 fs/只读操作不经沙箱——工作区路径约束即边界。不可信命令只能经 `run_command`+权限审批进入,或接入沙箱扩展。
- 传输:口令握手(`AGENT_KIT_TOKEN` 单令牌 / `AGENT_KIT_TOKENS` 多令牌集合,任一命中即可)防其他进程冒接入;TLS(`AGENT_KIT_TLS_CERT/KEY`,rustls)加密**全部连接**(控制 + 插件——Unix 上插件连接经 split I/O driver 多路复用,非 Unix 退回串行,见已知限制);SDK 三语言提供 tls/tlsInsecure 选项(控制与插件双端);证书配置无效时基座启动失败(fail-closed)。插件连接支持心跳(ping/pong,`AGENT_KIT_HEARTBEAT_MS`)与断线重连。
- 路径安全:文件三件套限定工作区根(manifest workdir > `AGENT_KIT_WORKDIR` > cwd),拒绝绝对路径与 `..`;目标路径 canonicalize + 规范化前缀断言防符号链接逃逸(悬空链接拒绝跟随)。
