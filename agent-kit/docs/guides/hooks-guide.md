# Hook 拦截器指南(全挂点)

> Hook 覆盖引擎层全部业务可见面:run 生命周期、LLM 调用、上下文组装、工具调用、记忆读写、挂起恢复——六类挂点八种能力。
> 源码:`core/src/contracts/hooks.rs`(契约+各挂点 fail 语义)、`core/src/engine/remote.rs`(RemoteHook 管线实现)。

## 挂点总览

| 挂点 | 方法 | 拦截 | 改写 | fail 语义 |
|---|---|---|---|---|
| run 级 | `before_run(ctx, input)` | ✓ 拦整个任务 | ✗ | fail-closed(拦截即不执行) |
| | `after_run(ctx, state)` | ✗ | ✗ | finished 与 failed 双路径都通知 |
| LLM 级 | `before_llm(ctx, req) -> Option<LlmRequest>` | ✓ | ✓ 改写请求 | hook 故障用原文(fail-open) |
| | `after_llm(ctx, req, resp)` | ✗ | ✗ | 流式增量不经此挂点 |
| 上下文级 | `on_context(ctx, &mut LlmRequest)` | ✓(Err) | ✓ 原地改写 | 同上 |
| 工具级 | `before_tool(ctx, call)` | ✓ | ✗ | 同上 |
| | `after_tool(ctx, call, result)` | ✗ | ✗ | 结果为预览(200 字符截断) |
| 记忆级 | `on_memory_write(ctx, source, key, value)` | ✓ 拒绝写入 | ✗ | 三条写入路径全覆盖 |
| | `on_memory_read(ctx, query, &mut Vec)` | ✗ | ✓ 可移除条目 | 出站脱敏/租户过滤 |
| 挂起恢复 | `on_suspend / on_resume` | ✗ | ✗ | 审批流通知 |

## 记忆写入的三条来源(MemorySource)

隐私/审计策略常需区分谁写的:

| source | 路径 | 触发时机 |
|---|---|---|
| `Model` | 模型经 `memory_write` 工具 | 模型主动记忆 |
| `Engine` | 引擎自动记忆 | run 结束存 last_answer |
| `Experience` | 经验自动沉淀 | 成功的非平凡 run |

## 执行顺序与并行语义

一次工具调用的完整检查链(precheck 内**顺序**执行——审批与拦截顺序确定):

```
① profile 白名单 → ② RBAC 裁决(deny/ask/挂起) → ③ hooks.before_tool → ④ 执行(只读可并行)
```

模型调用前:`on_context`(先)→ `before_llm`(后,llm 看到的是 context 已改写版)→ 发送。

## 前缀稳定性契约(on_context 的特殊责任)

**只应改 messages[0](system 头)或追加尾部消息。** 改写历史中段会破坏增量传输的前缀匹配与 KV Cache——引擎不阻止,由 hook 作者负责。

引擎侧配套保护:增量基准线的前缀比较**跳过 messages[0]**——hook 只改 system 头时增量不退化为全量重发;改了历史中段则必须全量(head-skip 语义,双向验证测试覆盖)。

## 热路径性能

- 无 hook 时零开销(hooks 空表早退)
- hook 改写为原地 `&mut`(不再克隆整份消息历史)
- `after_tool`/`after_llm` 收到的是预览而非全文

## 经管线接入(跨进程)

扩展进程声明 `implements: [{slot: "hooks", mode: "intercept"}]` + manifest 注册后,引擎把每次挂点事件经管线发 `hooks.on_run` / `hooks.on_llm` / `hooks.on_tool` 请求到扩展。before 阶段回 `{"intercept": "reason"}` 即拦截;`on_llm` 回带 `messages` 的完整对象即改写请求。RemoteHook 整体 fail-open(扩展故障不阻断主流程)。

## 典型用法对照

| 场景 | 用哪个挂点 |
|---|---|
| 任务配额/黑名单 | before_run |
| 任务级审计(成功/失败都记) | after_run |
| 合规声明注入 system | on_context(只改 messages[0]) |
| 敏感信息出站脱敏 | on_context / before_llm 改写 |
| prompt 出站审计 | after_llm |
| 工具调用审计/拦截 | before/after_tool |
| 记忆隐私策略(按来源拒写) | on_memory_write(判 source) |
| 记忆出站脱敏/租户过滤 | on_memory_read(移除条目) |
| 审批流通知 | on_suspend |
