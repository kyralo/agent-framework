# 运行循环设计（run_loop + guard）

> 代码：`core/src/engine/run_loop.rs`（1249 行）、`core/src/engine/guard.rs`。
> 相关：[协作设计](collaboration.md)（委派/黑板）、[评测设计](eval-system.md)（门）、[registry](registry-manifest.md)（profile 解析）。

## 状态机

![run_loop 状态机](../diagrams/run-loop-state-machine.svg)

`drive(rt, state, budget)` 是唯一的推进函数，显式状态 + 每次迁移 `rt.state.save(state)`：

1. **步骤边界检查** `guard::check_step`：`profile.max_steps` → `budget.exhausted()`（**cancels 任一置位** → 步数耗尽 → 时限超）。
2. **组装上下文**：context 槽位（默认 budget 两级压缩）产出 `LlmRequest`；hooks `on_context` 可改写。
3. **调用模型**：`rt.llm_for(profile)` 路由（`profile.llm="builtin"` → 内置 echo；命名模型 → `llm_models`；缺键 → 主模型）。流式实现发 `LlmDelta`。
4. **执行分支**（assistant 消息）：
   - `tool_calls` → `run_tool_batch`：并行批（Read 类）与串行副作用交错；`delegate`/`delegate_result` 是引擎保留名走 `Exec::Delegate` 特殊分发；Dangerous 工具被权限裁决 Ask 时 → **挂起**（存 resume_token，发 `RunSuspended`）。
   - 纯文本 → **评测门**（`profile.eval`：`judge:` 前缀走 LLM-as-judge，否则 evaluator 槽位；发 `EvalCompleted`；`require_pass` 未过 → run 失败）→ **评审门**（`profile.review`：critic profile 子运行审查，PASS 结束否则带反馈修订，`max_revisions` 硬顶）→ **Finished**。

## 预算树与取消

```rust
pub struct Budget {
    remaining_steps: Arc<AtomicU32>,     // 整树共享扣减
    deadline: Option<Instant>,
    cancels: Vec<Arc<AtomicBool>>,       // 组合标记：with_cancel 叠加
}
```

- 子运行经 `Parent { budget: budget.clone(), .. }` 拿到同一棵预算；`profile.max_steps` 在共享预算之上叠加每层上限。
- `with_cancel` 是**叠加**语义：嵌套异步委派时祖先 handle 的标记留在 Vec 里——cancel d-1，d-2 的预算同样在下一个步骤边界停（变异测试验证过替换语义会回归此缺陷）。
- 取消是**协作式**：已开始的工具调用不中断；`invoke_with_timeout` 为本地工具提供硬超时。

## 挂起/恢复

- 权限裁决 `Ask` → 状态机切 suspended，生成 `resume_token`（run:n 格式），发 `RunSuspended`。
- 入口侧恢复（SDK `resume(token, approve)` / 控制协议 `agent.resume`）：加载 RunState + 剩余预算（时限校验：恢复时剩余时间不足直接失败）→ `approve=false` 时工具结果为拒绝，模型继续决策。

## 异步委派（要点，详见[协作设计](collaboration.md)）

- `delegate {async:true}` → `start_handle` 返回 `(handle, cancel_flag)`——**同一个** Arc 挂进注册表条目与子运行 Budget（历史缺陷：两个不同 Arc 导致取消死代码）。
- 线程体用 RAII `AsyncRunningGuard` 保证计数递减（panic 安全）；spawn 失败走显式回退（计数回退 + 条目 failed）——该路径经 `test-hooks` feature 注入测试。
- 注册表上限 256，按创建序 `seq` 淘汰已结束条目（BTreeMap 字符串序 `d-10 < d-2` 的坑由 seq 修复）。
- `finish()` 取消判定是**双通道**：本 handle flag 置位，或错误消息 == Budget 固定文案 `"run cancelled by parent"`（嵌套祖先取消时本条目 flag 未置位）。普通失败即便消息含 "cancelled" 也判 failed（单元测试锚定四种分类）。
- 进程 draining：`supervisor` 等待 `in_flight + running_async_delegates()` 归零，上限 30s。

## 事件（16 种）

`RunStarted(parent_run_id/session_id/profile)` · `LlmDelta` · `ContextCompressed` · `TodoUpdated` · `ReviewLooped` · `EvalCompleted(answer_preview)` · `DelegateStarted(handle/profile)` · `LlmUsage(tokens/duration)` · `LlmResponded` · `ToolStarted/Finished` · `RunSuspended/Resumed` · `RunFinished/Failed`

订阅者：Frontend（CLI 渲染）、metrics、事件持久化（sqlite，供 inspect 回放）。
