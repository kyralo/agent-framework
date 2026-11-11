# 引擎内部机制

> 引擎只含机制、不含策略。本文按子模块逐个讲清数据流、状态迁移与关键决策的代码路径——读完能拿着源码走通每条链路。
>
> 源码:`core/src/engine/`。分层原则见 [architecture.md](architecture.md);工具调用与权限的完整链路分别在[工具指南](../guides/tool-development.md)与[安全指南](../guides/security-rbac.md)。

## 模块地图

| 模块 | 职责 | 关键文件 |
|---|---|---|
| transport | 帧编解码、握手能力协商、多路复用、取消、流式 | `transport/{codec,envelope,server}.rs` |
| run_loop | 内循环状态机、批次执行、delegate、评审门、状态栏 | `run_loop.rs` |
| guard | 权限执行点、预算(步数/时限/深度) | `guard.rs` |
| registry | 清单解析校验、槽位表、装配降级 | `registry/{manifest,slots,assemble}.rs` |
| state | 检查点、会话草稿区 | `state.rs` |
| events | 有界总线、实时分发 | `events.rs` |
| supervisor | 生命周期、控制连接、优雅关停 | `supervisor.rs` |
| remote | 管线槽位代理(llm/tools) + 增量历史 + 重试断路 | `remote.rs` |

能力子模块:`files/todos/team_notes/retrieval/memory/skills/blobs/circuit/metrics/mcp/experience`。

## run_loop:内循环状态机(引擎心脏)

`drive()` 是主循环,每次迭代按 `state.cursor` 分派——**每次迁移存一次检查点**是贯穿的不变量:

```
Cursor::AwaitModel
  ├─ guard::check_step:profile.max_steps?budget.exhausted? → 任一超限 → fail(Stopped)
  ├─ state.steps += 1;budget.spend_step()(原子,运行树共享)
  ├─ 上下文组装(全链路见上下文指南:notes注入→预算→压缩→溢盘→status_bar)
  ├─ llm.complete_stream(on_delta 发布 llm_delta 事件)     Err → fail
  ├─ 发布 LlmResponded;历史 push(msg)
  ├─ tool_calls 为空?
  │    ├─ 是 → 评审门(见下) → answer 定稿 → cursor=Done, status=Finished
  │    │        depth==0 时 memory.remember("last_answer")
  │    └─ 否 → pending_calls = tool_calls;cursor = RunTools{next:0}
  └─ save(state)                                          ← 检查点

Cursor::RunTools{next}
  ├─ next >= pending_calls.len()? → 清空 → AwaitModel → save → continue
  ├─ run_tool_batch(完整链路见工具指南) → Batch::Done{results,executed}
  │    → append_results(溢盘入历史) → cursor = RunTools{next+executed} → save
  └─ Batch::Suspended{…} → append已完成结果;游标指向挂起调用
       → status=Suspended;生成一次性 nonce;save;publish RunSuspended;return Ok

Cursor::Done → return
```

### 评审门(Done 前的插入逻辑)

```rust
if let Some(review) = profile.review {                    // 清单配了才启用
    if state.revisions < review.max_revisions {
        let critique = delegate(rt, state, budget, &ToolCall{              // critic 子运行
            name: "delegate",
            arguments: {"profile": review.critic,
                        "input": "原任务:{input}\n待审查:{answer}\n请审查…PASS 开头即认可"},
        });
        let passed = critique.content.trim().to_uppercase().starts_with("PASS");
        publish ReviewLooped{revision: revisions+1, passed};
        if !passed {
            state.revisions += 1;                          // 随检查点保存
            state.messages.push(user("评审反馈(第N轮):{critique}\n请修订"));
            state.cursor = AwaitModel;                     // 回模型修订
            save; continue;                                // 下一轮再过评审门
        }
    }
}
```

成本三重硬顶:`max_revisions`(引擎强制)、每轮修订消耗共享步数预算、critic 自身是子运行(depth 受限、不能挂起)。

### delegate:子运行的构造

```rust
// 校验:depth+1 > max_depth → error result;profile 存在 → error result
let child = start(rt, RunRequest{
    input, profile: Some(子profile), session_id: Some(父session),   // 同会话→共享草稿区/团队笔记
    roles: vec![], parent: Some(Parent{ run_id:父, depth:父+1,
                          budget: budget.clone(),          // Budget 内是 Arc<AtomicU32>——克隆共享同一份
                          roles: 父.roles }),              // 角色沿树传播
});
match child { Ok(c) if Finished → ToolResult::ok(c.answer), … }      // 只回最终答案
```

并行 delegate = flush_parallel 里 `Exec::Delegate` 分支——子运行在独立线程跑**完整的** start→drive 状态机;多路复用管线(按 run 分槽的增量快照)保证共用连接不互相退化。

### 状态栏(status_block)

每步从 RunState 现算(零额外状态、与检查点天然一致):steps/max_steps、run_id、profile、depth、revisions、工具调用计数(BTreeMap 从 messages 的 tool_calls 累计)、UTC 时间。经 `LlmRequest.status_bar` **独立协议字段**传输——不进 messages,不破坏增量前缀与 KV Cache(这一决策的来龙去脉见上下文指南"三条铁律")。

## transport:多路复用的读线程模型

握手(`handle_connection`):hello 帧带 `capabilities{multiplex,cancel,streaming,incremental_history}` + `max_in_flight` + `implements[]`(槽位+模式+工具声明) → 逐槽位对清单核对(protocol 版本/槽位存在/启用/同名同模式注册) → 回 hello_ack(accepted/rejected/能力回显) → **PluginConn::new 拉起该连接专属的读线程**。

```
读线程(每连接一个,read_loop):
  loop read_frame → 按 kind 分派:
    Response → waiters.remove(id) → 该 id 等待者的 mpsc 通道 send(Done(payload|error))
    Event    → waiters.get(id)(流式增量)→ send(Delta(payload));无等待者(已超时)→ 丢弃
    Cancel   → (插件→内核方向,当前未用)
  连接断开 → close():置 closed 原因 → 唤醒所有等待者(Err)→ notify 许可 CV

调用方(PluginConn::call_streaming):
  acquire_permit(deadline)          ← 并发许可:max_in_flight 把关(满则等 CV,超时报 saturated)
  分配 id = "c{seq++}";waiters.insert(id, tx)
  写帧(仅此处短暂持写锁):request + deadline_ms
  recv_timeout(deadline) 循环:
    Delta(payload) → on_delta 回调(流式增量上抛)
    Done(result)   → 返回
    超时           → try_cancel(仅 cancel 能力声明者发 cancel 帧)+ Err("timed out")
  CallSlot 析构(RAII):waiters.remove + release_permit ← 任何提前返回路径都清理
```

晚到的响应:等待者已注销 → 读线程发现 waiters 无此 id → 丢弃——**不会错位**(这是旧串行实现的真实 bug 的根治)。

## events:有界总线的非阻塞发布

```
publish(event):
  seq = next_seq++(单调)
  log(16K 环绕):满 → pop_front(丢最旧) → push(seq, event)
  逐订阅者 try_send(1024 有界通道):
    Full    → dropped++(首次打印警告)     ← 发布者永不被慢订阅者拖住
    Disconnected → 从订阅表移除
subscribe(handler):
  sync_channel(1024) + 独立消费线程(recv 循环调 handler)
  ← 慢订阅者只丢自己的事件,不阻塞内循环
mark()=当前 seq;since(from)=seq 之后的日志切片;oldest_seq()=环绕水位
  控制连接发现 oldest_seq < 请求起点 → 打印 "event log wrapped … incomplete" 告警
```

实测:3K 事件在 1ms 慢订阅者在场时 1.9ms 发布完成(丢弃 1974),无订阅者 10K 事件 1.1ms。

## guard:预算的原子共享

```rust
pub struct Budget { remaining_steps: Arc<AtomicU32>, deadline: Option<Instant> }
```

`budget.clone()` 克隆的是同一份 Arc——父运行与所有 delegate 子运行扣的是**同一原子计数**(fetch_sub 不会丢失更新);`deadline` 是绝对时刻。检查点**不保存**预算,恢复时按 `total_steps - state.steps` 重算(已知取舍:恢复后与崩溃前的瞬时预算可能不同)。

## registry:装配的降级决策

`Runtime::build(manifest, pipeline, frontend)`:先 `manifest.validate()`(一次性报全部问题:未知层/模块、单实现槽多扩展、坏 builtin、profile 引用未知角色/critic、review.max_revisions<1 等)→ 逐槽位:扩展插件已连接?→ 是则 Remote 代理(llm 带 fallback 选项+超时);否则 `missing()`:required 或 fallback:fail → 启动报错;否则 eprintln 降级内置。内置实例按 `builtin` 名路由(state_store: in_memory/file/sqlite;context: budget/simple/layered(摘要器 echo|llm);permission: read_only/rbac;sandbox: deny/local…)。

## supervisor:控制连接与优雅关停

控制连接握手(`role:"control"`)→ **等清单声明的插件到齐**(connect_timeout 内轮询,缺失打印)→ Runtime::build → hello_ack。此后串行处理请求:`run`(draining 时拒)/`resume`/`status`(health)/`scratch_put|get`(草稿区)/`shutdown`。**事件实时推送**:ControlFrontend.attach 订阅总线,每个事件作为 `event` 帧(id 为空)写控制连接——SDK 按 id 匹配响应、跳过事件帧(向后兼容);响应仍带完整 events 集合。

优雅关停状态机:`ShutdownState{draining, in_flight, started_at}`。SIGTERM/SIGINT(两个独立闭包,signal-hook 注册)→ draining=true + request_shutdown;run/resume 处理器 in_flight ±1;wait_shutdown 返回后轮询 in_flight(200ms,30s 上限)→ 归零干净退出 / 超时打印剩余强退。

## remote:调用链的完整顺序

```
RemoteLlm.complete_stream
  └─ call_remote:
       ① 断路器 allow? 打开 → 快速失败("circuit breaker open")
       ② build_payload(增量判断,详见上下文指南)
       ③ execute:重试循环(retries 次,指数退避 retry_wait·2^n)
            call_streaming(transport) → Err?
              history_miss → 不重试,直接上抛给 call_remote 的回退分支
              其他错误     → breaker.record(false);重试或耗尽
            Ok → breaker.record(true) → 返回
       ④ 失败(重试耗尽)且 fallback=Builtin → 降级调内置 echo(打警告)
       ⑤ history_miss 专属回退:remember_full + 全量重发一次(defining:true)
```

熔断器(`circuit.rs`):滑动窗口 10 次的位图循环移位;失败率 ≥60% → Open(拒绝);30s 冷却 → HalfOpen(放一个探测);探测成功 → Closed+窗口重置,失败 → 重新 Open。
