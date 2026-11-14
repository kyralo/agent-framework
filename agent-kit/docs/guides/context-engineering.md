# 上下文工程指南

> 上下文是 Agent 的眼睛——决定能力上限。本文以代码执行路径为骨架，讲清每次模型调用时上下文如何组装、何时压缩、怎样溢盘、增量怎么传、缓存为什么不失效。
>
> 源码锚点:`core/src/engine/run_loop.rs`(drive 状态机的 AwaitModel 分支)、`core/src/defaults/context.rs`(Simple/Budget/Layered)、`core/src/engine/blobs.rs`(溢盘)、`core/src/engine/remote.rs`(增量)。

## 全链路总览：一次模型调用的上下文之旅

模型每被调用一次(`run_loop.rs` 的 `AwaitModel` 分支)，上下文按以下顺序流经五个站点：

```
state.notes + state.messages(历史)
        │
        ▼
① notes 组装            run_loop.rs L215-232
   ├─ 待办板注入(第一条)  rt.todos.note(run_id) → "## Current plan\n- [ ] 步骤…"
   ├─ Skills 目录注入    skill_catalog() → "## Available Skills\n- **deploy**: …"
   └─ 记忆 notes         state.notes(含压缩点引用提示)
        │
        ▼
② 预算计算              limits.context_budget(0 → usize::MAX 不限)
        │
        ▼
③ 组装器压缩            context.assemble(system, messages, notes, budget)
   ├─ simple:   全量透传
   ├─ budget:   截断旧工具结果 → 滚动窗口
   └─ layered:  噪声删除 → 截断 → LLM摘要 → 滚动窗口(见下文逐层拆解)
        │
        ▼
④ 压缩报告处理          run_loop.rs L239-263
   ├─ dropped 非空 → 溢盘 → notes 追加引用提示(压缩点不丢信息)
   └─ 发布 ContextCompressed 事件 {trimmed, dropped, pruned, summarized}
        │
        ▼
⑤ LlmRequest 构造       messages=组装结果(纯历史), status_bar=独立字段
        │
        ▼
   RemoteLlm.call_remote ──增量判断──▶ 全量(defining) 或 后缀(history_base)
```

**关键不变量**:`LlmRequest.messages` 是纯对话历史(追加式)——每步变化的内容(状态栏)走独立字段，这是增量传输与 KV Cache 的地基。

## 分层压缩管线：LayeredAssembler 逐层拆解

入口:`assemble_for_task(system, history, notes, budget, task_query)`(带任务目标的版本，`TaskAwareAssembler` 契约)。**不超预算直接透传**(`used(msgs) > budget` 为假时零处理——自适应窗口：任务初期保留原始信息给信息收集)。

### 层 A:噪声直接删除(§2.7.4 第 2 层)

```rust
// context.rs LayeredAssembler::assemble_for_task
for m in msgs.iter_mut() {
    if m.role == Role::Tool && Self::is_noise(&m.content) && !m.content.contains(COMPRESSED_MARK) {
        m.content = format!("{} [noise removed]", COMPRESSED_MARK);
        pruned += 1;
    }
}
```

噪声判定 `is_noise()`(三个条件全过才删)：

```rust
fn is_noise(content: &str) -> bool {
    if content.len() < 500 { return false; }          // 短内容不判
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() < 20 { return false; }             // 行数太少不判
    // 统计非空行重复率:同一行(去空白)出现 ≥3 次视为导航/分页模式
    let mut counts: HashMap<&str, usize> = ...;
    repeated * 10 > total * 6                         // 重复行占比 > 60% → 噪声
}
```

**为什么噪声删除在截断之前**：截断会把工具内容替换成占位符——先截断，噪声检测就没有输入了(这是测试驱动出的顺序，最初按书中序号实现是截断在前，测试 `layer2_prunes_repetitive_noise` 失败暴露)。原则:**对噪声做摘要或保留占位符都是浪费 token,直接删**。

### 层 B:截断旧工具结果(保条数)

```rust
let mut i = 0;
while i < msgs.len() && over1 {
    if msgs[i].role == Role::Tool && msgs[i].content.len() > TRIM_MIN /*64*/ 
       && !msgs[i].content.contains(COMPRESSED_MARK) {
        let n = msgs[i].content.len();
        msgs[i].content = format!("[tool result trimmed: {n} chars]");
        trimmed += 1;
        over1 = used(&msgs) > budget;    // 每截一条重算是否已达标
    }
    i += 1;
}
```

从最旧开始;**只改 content 不删条数**——assistant 消息里的 `tool_calls` 与 tool 结果的配对关系是协议约束，断配对会让模型困惑。`used()` 计费 = 每条 `content.len() + 16`(结构开销折算)。

### 层 C:上下文感知 LLM 摘要(§2.7.4 策略四)

> 摘要器选择:缺省 `EchoSummarizer`(抽取每段首行,零 LLM 调用——`defaults/context.rs`);
> `context.summarizer = "llm"` 装配真实 LLM 摘要(经当前模型层,调用计入 LlmUsage 事件与 metrics)。
> 生产依赖此层压缩时显式配置真实摘要。

```rust
// 只在层 A/B 后仍超预算时触发
if let Some((summary, count)) = self.summarize_old_turns(task_query, &msgs) {
    let cutoff = msgs.len().saturating_sub(4);   // 保留最近 4 条
    msgs.drain(..cutoff);                        // 整体移除旧轮
    msgs.insert(0, Message::system(summary));    // 替换为一条摘要消息
    summarized = count;
}
```

`summarize_old_turns` 的完整决策链：

```rust
fn summarize_old_turns(&self, query: &str, msgs: &[Message]) -> Option<(String, usize)> {
    let summarizer = self.summarizer.as_ref()?;          // ① 未配置 Summarizer → 跳过
    if failures >= max /*3*/ { return None; }            // ② 熔断打开 → 跳过
    let cutoff = msgs.len().saturating_sub(4);
    let old = msgs[..cutoff].filter(|m| 
        !m.content.contains(COMPRESSED_MARK)             // ③ 防重复:已压缩的跳过
        && !m.content.is_empty());                       
    if old.len() < 2 { return None; }                    // ④ 太少不值得
    match summarizer.summarize(query, &joined) {         // ⑤ 调 LLM,query 是当前任务
        Ok(s)  => { failures=0; Some(("[COMPRESSED] (summarized N turns)\n"+s, n)) }
        Err(_) => { failures+=1; 熔断计数; None }         // ⑥ 失败计入熔断
    }
}
```

四个护栏的来源：**查询意图**(`query` 参数——书中实验：上下文感知比盲压缩省 76% token,150K→2K 仍保关键信息)、**防重复标记**(`[COMPRESSED]` 前缀，已压缩内容永不被再次处理——书中策略六)、**熔断器**(连续 3 次失败停用——书中"大量会话被困在反复压缩失败的循环中烧钱")、**整体替换**而非原地截短(缓存语义，见 §2.7.3)。

`Summarizer` 是契约(`contracts/context.rs`),生产实现可对接主模型或专用小模型——书中"压缩模块本身要接近主模型的能力"。

### 层 D:滚动窗口(最后手段)

```rust
let mut start = 0;
while over1 && start + 1 < msgs.len() {
    start += 1;
    while start < msgs.len() && msgs[start].role == Role::Tool {
        start += 1;                   // 窗口起点必须落在 user/assistant 上
    }
    over1 = used(&msgs[start..]) > budget;
}
let start = start.min(msgs.len().saturating_sub(1));   // 至少保留最后一条
let dropped: Vec<Message> = msgs.drain(..start).collect();  // 丢弃段带回
```

**不悬空约束**：若窗口从 tool 消息开始，该结果对应的调用已被丢弃——工具结果脱离调用悬空。所以内层循环跳过连续的 tool 消息。

## 压缩点不丢信息(引擎侧收尾)

层 D 丢弃的消息**不会消失**，run_loop 在组装器返回后处理(`run_loop.rs`):

```rust
if assembled.compressed() {
    if !assembled.dropped.is_empty() {
        let text = assembled.dropped.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n");
        match rt.blobs.spill(&text) {                              // 溢盘到 blobs/
            Ok(reference) => state.notes.push(format!(
                "{count} older messages were dropped...stored as reference {id}; \
                 use read_reference with {{\"id\":\"{id}\"}} to view")),
            Err(e) => eprintln!(...)                               // 溢盘失败只告警
        }
    }
    rt.bus.publish(Event::ContextCompressed { .. });               // 可观测
}
```

下一轮组装时这条 note 进入 system 头——模型知道有被丢弃的内容且能按需取回。**这个位置同时是"模型参与摘要"的机制位**：把溢盘动作换成摘要调用，预算判断/事件/notes 注入全部复用。

## 大结果溢盘：写入时止血(在压缩之前就发生)

位置不在组装器，而在**工具结果写回历史时**(`run_loop.rs append_results → maybe_spill`):

```rust
fn maybe_spill(rt: &Runtime, result: ToolResult) -> String {
    let cap = rt.limits.result_ref_bytes as usize;       // 默认 65536,0=关
    if cap == 0 || result.content.len() <= cap { return result.content; }
    match rt.blobs.spill(&result.content) {
        Ok(reference) => summary_text(&reference),       // 历史只留这一行
        Err(_) => result.content,                        // fail-open:落盘失败保留原文
    }
}
```

溢盘文件按内容寻址(`b-{fnv64}`,天然去重)写入 `AGENT_KIT_STATE_DIR/blobs/`;摘要文本告诉模型如何经 `read_reference`(只读工具,单次上限 256KB)取回。**与压缩管线的分工**：溢盘在源头防大结果进历史(第一道)，压缩处理已经进来的膨胀(第二道)。实测:200KB 结果后下一次上下文 200,026 → 178 字符。

## 增量历史传输：前缀校验的完整决策

组装完成后的 `LlmRequest` 到达 `RemoteLlm`(`remote.rs`),增量路径：

```
call_remote(ctx, req, on_delta)
  ├─ build_payload(run_id, req)
  │   ├─ 未声明 incremental_history → 全量 payload(messages 完整)
  │   └─ 声明了 → base_of(run_id, req):
  │       ├─ 按 run 分槽取快照(HistoryCache,LRU 8 运行)
  │       ├─ 前缀匹配: req.messages[..snapshot.len()] == snapshot ?
  │       │   ├─ 是且更长 → 增量:messages=后缀, history_base={id, count}
  │       │   │            remember_suffix(更新快照)
  │       │   └─ 否(不匹配/变短) → remember_full:
  │       │       epoch=连接级全局单调++ → 新基准 id "h{n}"
  │       │       payload 带 history_base={id, count, defining:true}
  │       └─ 插件侧(SDK):defining → 建缓存;否则 拼接缓存+后缀重建全量
  │           └─ 缓存未命中 → 回错误码 history_miss
  ├─ execute(带重试×指数退避 + 断路器;history_miss 不重试直接上抛)
  └─ 收到 history_miss → remember_full + 全量重发一次(新基准线)
```

三个设计点的 why:

- **按 run 分槽**:并行 delegate 子运行共用一条连接，各自的历史序列交错——单快照会互相踢成全量。分槽后各自保有基准线(测试 `parallel_children_keep_their_own_history_lines` 验证三个互不相同的 base id)。
- **基准 id 连接级全局单调**(不是每 run 各自从 1 数)：分槽初期两个子运行的 id 会撞成 "h1"——插件缓存按 id 索引，同名互相污染。全局单调保证整条连接上 id 唯一。
- **defining 消歧标记**:`(id, count=2, messages=2)` 无法区分"定义性全量"与"恰好等长的增量后缀"——缓存被逐出时假插件会把增量当定义性，miss 永不触发。定义性发送显式带 `defining:true`,SDK 按它决定"建缓存"还是"拼缓存"。

## 前缀稳定性：三条铁律(违反任一，增量退化全量 + KV Cache 失效)

1. **system 头与较早历史不改写**——压缩只发生在边界(丢弃旧段/整体替换)，绝不原地改中间内容。
2. **每步变化的内容绝不进 messages**——状态栏走 `LlmRequest.status_bar` 独立字段。
3. **摘要用整体替换**(旧轮 → 一条摘要消息)，不做逐条截短——保留下轮的 thinking 前缀也已变化，不如让模型从摘要重新推理(Anthropic 推荐,§2.7.3)。

> **真实教训(为什么有铁律 2)**:状态栏最初注入 notes(并进 system 头)。status_block 每步变(steps 1→2→3、时间在走)→ system 消息每步不同 → `base_of` 前缀校验从第二次调用起永远失败 → 增量全部退化全量。测试 `incremental_history_sends_only_the_suffix` 全红暴露。修复演进:notes(❌ 改 system)→ messages 末尾追加(❌ 仍算历史一部分,前缀校验把状态栏计入后不匹配)→ **独立协议字段**(✅ messages 保持纯历史)。这印证了 §2.3.4"缓存作为架构约束"：动态内容放哪不是风格问题，是架构决策。

## 隔离优于压缩(§2.7.6)

delegate 子运行拿独立上下文、只回最终答案——数万 token 的搜索中间过程随子运行上下文一起丢弃，主上下文只增加两条消息(任务描述+结论)。这是用隔离代替压缩：噪声从一开始就与主上下文绝缘，主上下文前缀完全不受影响，也不需要任何 LLM 调用。代价是子运行看不到主上下文——任务描述必须自包含。

## 组装上下文的静态/动态分层(为什么不乱放)

system 头由 `system_head()` 拼接，内容按变化频率从慢到快：

```
profile 系统提示(每 run 不变) → Skills 目录(启动后不变) → 待办板(模型主动改,低频)
  → 记忆 notes(低频) → 压缩点引用提示(压缩发生时才有)
```

状态栏(每步必变)在体系之外走独立字段。原则一句话：**变的东西和不变的东西各就各位，前缀稳定性由构造保证**。

## 配置速查

| 配置 | 默认 | 作用 |
|---|---|---|
| `limits.context_budget` | 24000 | 字符预算(0 不限；≈4 字符/token) |
| `limits.result_ref_bytes` | 65536 | 溢盘阈值(0 关闭) |
| `profiles.*.compression` | breadth | 任务相关性(breadth/depth/inspiration) |
| `layers.capability.context.builtin` | budget | simple/budget;layered 需配 Summarizer 后经代码装配 |
