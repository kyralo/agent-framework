# 多 Agent 协作设计（委派 + 黑板）

> 代码：`run_loop.rs`（DelegateRegistry）、`team_notes.rs`、`guard.rs`（组合取消）。
> 路线图与方案评估：[multi-agent](../../architecture/multi-agent.md)。

## 委派：同步与异步

**同步 delegate**：父运行内联驱动子 `start()`，同一预算树、同一会话（黑板/草稿区共享）、角色沿树传播、深度 +1（`max_depth` 对链式委派生效）。

**异步 delegate**（`async: true`）：
- `start_handle(profile)` 返回 `(handle, cancel_flag)`——注册表条目与子运行 Budget 持有**同一个**取消 Arc。
- 子运行在独立线程 `Builder::spawn`（命名 `async-delegate-{handle}`）驱动；线程**预生成 child_run_id** 并经 `start_with_run_id` 传入——取消/失败走 Err 路径拿不到 RunState，`delegate_result` 仍能凭 run_id 回放子运行；RAII guard 保证进程级计数递减（panic 安全）；spawn 失败 → 计数回退 + 条目 failed + 错误结果（`test-hooks` feature 注入测试，变异验证过 fetch_sub 缺失会被抓）。
- 父运行立即拿到 handle + `DelegateStarted` 事件；`delegate_result {handle}` 轮询（running/cancelling/finished/failed/cancelled + child_run_id），`{cancel:true}` 置位取消。

## 取消传播（组合标记）

`Budget.cancels: Vec<Arc<AtomicBool>>`：

- `with_cancel` **叠加**；克隆沿树携带全部祖先标记。
- root → d-1 → d-2：cancel d-1 → d-1 与 d-2 都在下一个步骤边界停；d-2 未被直接 cancel，`finish()` 凭 Budget 固定文案 `"run cancelled by parent"` 判 cancelled（双通道：flag 置位 或 固定文案；普通失败含 "cancelled" 不会误标）。
- 测试：`nested_async_delegate_cancel_propagates_to_grandchildren`（WaitForHandle 会合工具消除"cancel 先到、孙委派未生成"的调度竞态）。

## 团队黑板（team_notes.rs）

- **广播板**：`__team_notes` 命名空间，同会话所有运行可见；上限 100 条；写入（满板检查/CAS/追加/回写）全程持**进程内写锁**——并发 RMW 不再互相覆盖。
- **CAS 乐观锁**：`expect_version` 声明所见板头，不匹配即冲突（模型重读重试）。
- **私有收件箱**：`to` 指向 run_id/profile 的条目进 `__team_inbox:<recipient>`，不占板上限（板满仍可定向投递——测试锚定）；`for` 读 = 广播 + 自己的收件箱（peek 不清除）；**合并发生在判空之后**（只有定向消息、无广播时收件箱不被吞）。
- **自动投递（真信箱语义）**：`to=<活跃 run_id>` 的消息由 run_loop 在目标**下一组装周期**以 `[inbox] 来自 <from>：…` 的 user 消息注入历史（`take_inbox` 消费即清除，持写入锁与投递互斥）——对已运行实例的对话往返由此成立：发消息 → 目标看到 → 目标经黑板 `to=<发送者>` 回复 → 发送者收件箱可读。
- 边界：写锁是进程内的——多进程共享远端 state_store 时 RMW 竞态仍在（见[已知限制](../../process/known-limitations.md)）。

## 事件与可观测

- `DelegateStarted { run_id, handle, profile }` 通知父运行。

## 预算再协商（budget_grant）

- 异步子运行获得**独立**预算：`fork_detached(granted)`，授予额 = min(父剩余, profile.max_steps)；deadline 继承父；取消标记复制（嵌套传播不变）。
- `budget_grant {handle, steps}`：父运行从自己剩余步数**转入**子预算——总上限不被突破；仅父可调（parent_run_id 校验），步数不足即报错。

## 重启恢复（异步委派持久化）

- 委派条目（handle/profile/session/child_run_id/status）落 scratch `__delegate_registry`（变更即全量重写）。
- 基座重启：`recover_interrupted_delegates` 把 running/cancelling 的子运行**转为挂起**（合成 nonce）并登记 RunRegistry——标准 `agent.resume` 续跑；`delegate_result` 对中断条目返回 interrupted 视图 + 恢复令牌。

## 运行注册表（RunRegistry）

- **全部活跃运行**（根 / 同步子 / 异步子）在 `start_with_run_id` 登记（run_id/profile/depth/parent/session/status/steps/started_at）；终态由 start/resume 收尾摘除，**挂起保留**（可寻址/可恢复）。
- 每模型步 `touch` 步数；`list()` 按启动序返回——控制面 `agent.list_runs` 与三语言 SDK `listRuns()` 的数据源。
- 用途：多 Agent 寻址（向活跃 run_id 投递消息）、容量观测、调试（哪个 run 在跑什么 profile）。
- `delegate_result` 返回 `child_run_id`——可经 inspect 按子运行回放。
