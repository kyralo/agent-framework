# 工具开发指南

> 工具是最影响 Agent 效果的部分。本文按一次工具调用从模型输出到结果回填的完整代码路径讲清治理机制，再覆盖内置工具全景与生态接入(MCP/Skills)。
>
> 源码锚点:`core/src/engine/run_loop.rs`(run_tool_batch/precheck/flush_parallel)、`core/src/engine/tool_registry.rs`、`core/src/defaults/tools.rs`、`files.rs`、`retrieval.rs`、`mcp.rs`、`skills.rs`。

## 全链路总览:一次工具调用的完整代码路径

```
模型返回 assistant 消息(带 tool_calls) → state.pending_calls = msg.tool_calls
        │ cursor = RunTools{next:0},保存检查点
        ▼
run_tool_batch(rt, state, budget, start)              run_loop.rs
  │
  ├─ 逐个调用 precheck(rt, state, call, ctx):         (顺序执行——审批顺序确定)
  │    ① profile 白名单   tool_allowed?               否 → Prepared::Ready(error)
  │    ② delegate?        name == "delegate"          是 → Prepared::Delegate
  │    ③ 查注册表         rt.tools.get(name)          无 → Prepared::Ready(unknown tool)
  │    ④ RBAC 裁决        guard::authorize(见安全指南) Deny→Ready(error)/Ask→挂起或放行/Run→继续
  │    ⑤ hooks 前置       hook.before_tool(ctx, call)  Err → Ready(blocked by hook)
  │    → Prepared::Run{tool}
  │
  ├─ 分派决策:
  │    Run 且 side_effect==Read 且 并行槽未满(< parallel_tools) 
  │        → 入并行批次 batch.push((call, ctx, Exec::Tool))
  │    Delegate 且并行槽未满 → batch.push((…, Exec::Delegate))
  │    写类 / 槽满 / Ready(有现成结果) 
  │        → flush_parallel(先清空已积批次) → 串行执行 → finish_call → results.push
  │
  ├─ flush_parallel(batch):                           多线程并发
  │    len==1 → 直接执行(免线程开销)
  │    len>1  → std::thread::scope 逐个 spawn:
  │              Exec::Tool(t)   → t.invoke(ctx, args)
  │              Exec::Delegate  → delegate(rt, state, budget, call)  ← 子运行在
  │              │                                                      自己线程跑完整状态机
  │              join 全部 → 按调用顺序 zip 回填 → 每个调 finish_call
  │
  ├─ finish_call(每个工具,无论并行/串行):
  │    hooks 后置 after_tool → trace → publish ToolFinished{is_error}
  │
  └─ 返回 Batch::Done{results(按调用顺序), executed} 或 Batch::Suspended{…}
        │ Suspended:先 append 已完成结果,游标指向被挂起调用,存检查点
        ▼
append_results: results 逐条 → maybe_spill(超阈值溢盘) → Message::tool_result 入历史
        │ cursor = RunTools{next+executed},保存检查点
        ▼
全部完成 → cursor = AwaitModel → 回到模型(观察回填)
```

**顺序与并行的分界线**:④⑤(权限+hooks)在分派**之前**顺序执行——审批顺序、hook 拦截顺序确定;执行阶段才并行。写类工具永远串行且作为批次边界(flush 在前的批次)——副作用顺序必须可预测。

## 工具契约与 ACI 防呆

```python
class MyTool(Tool):
    def spec(self):
        return ToolSpec(
            name="search_docs",
            description="Search internal docs. Use when asked about company policies. "
                        "Do not use for general web questions.",   # 路由条件:何时该用/不该用
            parameters={"type": "object",
                        "properties": {"query": {"type": "string", "description": "search terms"}},
                        "required": ["query"]},
            side_effect="read",      # read/write/dangerous → 权限走向+并行性
            timeout_ms=5000,         # 引擎强制(不是建议)
        )
    def invoke(self, ctx, args):
        if ctx.cancelled(): ...          # 引擎超时后发 cancel;长任务轮询提前退出
        return ToolResult.ok("…")
        # 失败:ToolResult.error("…") —— 以模型可读文本回传,模型可自我修正
        # 绝不抛异常中断运行——引擎会捕获转错误结果,但显式 error 带更准确的上下文
```

**ACI 防呆原则**(§1.2.2):description 写成路由条件("何时该用我"比"我能做什么"重要,给出反例减少误触发);错误信息可指导修正——内置范例是 `file_edit`:找不到旧串时报"not found"并附最接近的候选片段,模型下一轮直接修正。

**注册约束**(`tool_registry.rs`):名字全局唯一(重复装配报错)、非空、`delegate` 为引擎保留。注册入口:进程内 `tools.register(Arc::new(MyTool))`;经管线 `manifest.tools.extensions`(插件握手时上报 specs)。

## 引擎承担的治理(工具实现不用管)

| 机制 | 触发点 | 行为 |
|---|---|---|
| 超时强制 | RemoteTool 调用 | 超过 `timeout_ms` 断开等待 + cancel 帧 + 错误结果(实测 100ms 工具超时后 0.35s 内继续,不等插件睡醒) |
| 并行/串行 | run_tool_batch 分派 | 只读+delegate 并行(上限 `parallel_tools`);写串行批次边界;结果按调用顺序写回 |
| 权限 | precheck ④ | RBAC 裁决/审批挂起/被拒工具从模型视野移除(详见[安全指南](security-rbac.md)) |
| 大结果 | append_results | 超 `result_ref_bytes` 溢盘为引用,历史留摘要(详见[上下文指南](context-engineering.md)) |
| 幂等 | payload 透传 | `idempotency_key = run_id:call_id`;恢复后同一次调用不重复执行副作用 |
| 工具隐藏 | specs_for | 被 Deny 的工具不出现在发给模型的清单 |

## 内置工具全景

**始终注册**(assemble 时):`clock`(时间感知)、`read_reference`(溢盘取回,单次上限 256KB)、`todo_write`(规划:整体替换待办,计划每步注入 system 头,随检查点保存)、`team_note_write/read`(会话级共享黑板:每条带 version+run_id,并发写可追溯)、`file_read/edit/write`(见下)。

**文件三件套**(`files.rs`,始终注册)——通用 Agent 的基座(Coding Agent 验证过的设计):

| 工具 | 副作用 | 防呆设计 |
|---|---|---|
| `file_read(path, offset?, length?)` | read | 超 64KB 截断并提示 `use offset=N to read more` |
| `file_edit(path, old_string, new_string)` | write(需审批) | **旧串必须恰好出现 1 次**:0 次报错+最接近候选;多次报错并要求加上下文消歧 |
| `file_write(path, content)` | write | 自动建父目录;整文件重写 |

三者共享 `Workspace` 安全层:限定工作区根(manifest workdir > `AGENT_KIT_WORKDIR` > cwd)内,拒绝绝对路径与 `..`;canonicalize 前缀断言防符号链接逃逸。

**环境变量开关**:`AGENT_KIT_RAG=on` → `retrieval_add/search`;`AGENT_KIT_MEMORY=on` → `memory_write/read`(见[记忆指南](memory-and-rag.md));`AGENT_KIT_SKILLS_DIR=skills` → `skill_load`(见下)。

## MCP 生态接入(`mcp.rs`)

```rust
register_mcp_tools(&mut tool_registry, "npx",
    &["-y", "@modelcontextprotocol/server-filesystem", "/data"])?;
```

执行路径:spawn MCP server 子进程(stdio,JSON-RPC 2.0)→ `initialize` 握手(协议版本+能力声明)→ `tools/list` 发现 → 每个 MCP 工具构造为 `McpTool`(impl Tool,享受引擎全部治理)→ 注册进 ToolRegistry。调用时 `tools/call {name, arguments}` → 响应的 `content[0].text` 转为 ToolResult。模型视角:MCP 工具与内置工具无差别(统一 ToolSpec)。

## Skills 渐进披露(`skills.rs`,§2.5)

`skills/<name>/SKILL.md`:`---` 包裹的 frontmatter(name+description,零依赖手写解析)+ 正文。

三层执行路径:启动时 `SkillRegistry::scan` 递归发现 → frontmatter 生成目录(`## Available Skills`)注入 system 头(**常驻,启动后不变**——缓存友好)→ 模型命中后调 `skill_load(name)` → 首次读取正文(去 frontmatter,缓存)→ 作为 tool result 进入上下文 → 细则子文档按需 `file_read`。外部参考：Cursor 公开分享该模式使其 MCP 工具 token 消耗 **-46.9%**（外部数据，本项目未复测）。

description 的写法直接决定路由质量:写成路由条件并给反例——"Use when deploying to production. Do not use for local dev." 而非 "Help with deployment"(过宽=误触发)。

## 工具太多:索引模式(§4.4)

`specs_for` 尾部:工具数 > 20 自动切换——请求里只带 name+一行描述(parameters 置空,description 追加 "(use tool_detail for full parameters)")。防止 5 个 MCP server 的数万 token 定义吃掉三成上下文。模型"看名 → 需要时查详情 → 调用",与 Skills 同一披露哲学。

## 四范式组合(非并列)

生产中范式按场景搭配。三语言 `demo/paradigm*.?s` 演示一条流水线:Planning(`todo_write` 三步计划)→ Tool Use(`fetch_data`)→ Multi-agent(`delegate` checker + `team_note` 共享发现)→ Reflection(评审门打回 v1 → 修订 v2 → PASS)——每个环节的输出是下一环节的输入,一条 `ParadigmLlm` 按消息内容路由三种角色。
