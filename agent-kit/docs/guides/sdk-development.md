# SDK 开发指南(Java / Python / TypeScript)

> 三语言 SDK 对等。本文按"启动→插件连接→请求分发→控制连接"的代码路径讲透 SDK 内部，再覆盖 SPI/适配器/管线能力。
>
> 源码:`sdk-python/agentkit/{runtime,entry}.py`、`sdk-java/.../runtime/`、`sdk-typescript/src/{runtime,entry}.ts`。

## 启动路径:AgentKit.start() 逐步执行

以 Python 为例(`entry.py`,三语言同构):

```
AgentKit(manifest, plugin, base).start()
  ├─ ① 解析基座路径:base 参数 → AGENT_KIT_BASE → _find_embedded_base()
  │      (扫描 agentkit/bin/agent-kit —— pip wheel 内嵌,装完即用无需 Rust)
  ├─ ② token = 随机生成(Java UUID / Python token_hex / TS crypto.randomUUID)
  ├─ ③ spawn 基座子进程:
  │      [base, "serve", "--manifest", …, "--listen", "127.0.0.1:0", "--exit-on-stdin-eof"]
  │      env 注入 AGENT_KIT_TOKEN;stdin 保持打开(管道关闭=基座自动退出)
  ├─ ④ 读 stdout 直到 "AGENT_KIT_READY host:port" 行(独立读线程;超时 startup_timeout)
  │      其余 stdout 行 → 转 stderr(基座 stdout 只留协议行)
  ├─ ⑤ plugin.connect(host, port, token, retry_for):
  │      TCP 连接(失败按 100ms 重试到期限) → nodelay → handshake(见下)
  │      → serve() 挂读循环(后台线程)
  ├─ ⑥ ControlClient.connect:TCP → hello{role:"control", token} → 等 hello_ack
  │      (基座侧此时等清单插件到齐→装配→ack;装配失败 ack 带 error)
  └─ 返回 AgentKit{base进程, plugin, control}
```

## 插件连接:握手与请求分发(runtime.py PluginRuntime)

### 握手(能力协商)

```python
hello = {"protocol": 1, "role": "plugin", "plugin": name, "version": …,
         "token": token,                                   # 基座设了口令则必带
         "capabilities": {"multiplex": True, "cancel": True,
                          "streaming": llm.streaming(),     # 模型层声明才有
                          "incremental_history": True},
         "max_in_flight": 16,
         "implements": [ {"slot":"llm","mode":"replace"},
                         {"slot":"tools","mode":"add","tools":[specs…]} ]}
# 基座逐槽位对清单核对 → hello_ack{accepted[], rejected[](带原因)}
# 全部被拒 → 异常(检查 manifest.toml);部分拒绝 → stderr 警告
```

### 请求分发(多路复用)

```
serve() 读循环(单线程):
  recv 帧 → kind 分派:
    REQUEST → executor.submit(handle(frame))       ← 线程池(Java/Python)或异步(TS)
    CANCEL  → active[frame.id].mark_cancelled()    ← 调用上下文标记取消

handle(req):                                        ← 每请求一个工作单元
  ctx = CallContext(trace_id, run_id, idempotency_key, roles=[payload.roles])
  active[req.id] = ctx                              ← 供 cancel 帧定位
  try: reply = dispatch(req, ctx)
       ├─ llm.complete:
       │    ① rebuild_history(req):                ← 增量重建(业务模型层零感知)
       │        hb = payload.history_base;无 → 原样返回
       │        defining=true  → 缓存[id]=messages(建基准线)
       │        否则            → full = 缓存[id] + messages(拼接后缀)
       │                        缓存未命中 → throw history_miss → 内核全量重发
       │    ② llm.streaming()?
       │        是 → complete_stream(ctx, rebuilt, live_deltas):
       │             live_deltas.text(s) → 每次:构造 event 帧{seq++, text}
       │                               → synchronized(out) 写帧   ← 边生成边写
       │        否 → complete(ctx, rebuilt)
       │    ③ 返回 response 帧(最终完整消息)
       ├─ tools.invoke → 查 tools 表(未知名→unknown_tool)→ invoke → response
       └─ 其他 → failure(unsupported)
  except → failure(plugin_error, e)
  finally: active.remove(req.id)
  synchronized(out) 写 reply                        ← 写锁保证帧不交错
```

**流式的顺序保证**:增量帧在生成的同时写出(同一工作线程,顺序天然保持);最终 response 由 handle 末尾写——同一把 `out` 锁串行化所有写出。

## 控制连接(entry ControlClient:Python/Java/TS 同构)

```
connect: TCP/TLS → hello{role:"control", token} → 等 hello_ack
启动读线程:
  recv 循环:                                        ← 事件帧穿插在响应之前!
    kind==EVENT → 忽略(实时增量事件;run 响应 payload 已带完整事件集)
    kind==RESPONSE → 按 id 从 pending 表取出等待者并完成它
    EOF/读错误 → 唤醒所有 pending(抛 "base closed the control connection")
call(method, payload):
  id="r{n}" → 注册 pending → 写 request 帧(写锁保证帧不交错)
  等待自己的 pending 完成 → error 存在则 throw AgentException(code, message)
```

**并发语义**:读线程按请求 id 分发后,同一控制连接可并发 `run()`;`cancel(run_id)` 在
run 等待结果期间也能送达(与 Rust 控制面 `agent.run`/`agent.cancel` 的并发语义对齐)。
**SDK 必须容忍事件帧先于响应到达**——按 id 匹配、跳过事件帧是共同兼容契约。

## SPI 接口与槽位

| 接口 | 槽位/模式 | 管线 | 说明 |
|---|---|---|---|
| `LlmProvider` | llm/replace | ✅ | `name()/complete()`;流式可选重写 `streaming()/complete_stream()` |
| `Tool` | tools/add | ✅ | `spec()/invoke()`;多实现并存 |
| `PermissionPolicy` | permission/replace | ✅ | fail-closed:插件失败/超时一律 Deny |
| `Hook` | hooks/intercept | ✅ | fail-open;六类挂点全分发(onRun/onLlm/onTool/onContext/onMemoryWrite/onMemoryRead/onSuspend/onResume) |
| `ContextAssembler` / `Planner` / `Tracer` / `Evaluator` / `Guardrail` / `MemoryStore` / `Sandbox` / `StateStore` | 各槽位 | ✅ | 三语言 SDK 全支持:builder/kwargs/options 注册,握手声明,dispatch 全量(Java SPI 已对齐线上协议) |

模型层流式的默认实现:未重写 `complete_stream` 时自动调 `complete` 后一次性发出全部文本——旧实现零改动获得统一的"一次增量"事件流。

## OpenAI 兼容适配器(三语言内置)

支持 OpenAI/Azure/Ollama/vLLM 等 `/v1/chat/completions` 端点。共同能力:

| 能力 | 实现 |
|---|---|
| 流式 | SSE 逐行解析 `data: {...}`;delta.content 累积(Python urllib 逐行 / Java InputStream BufferedReader / TS ReadableStream+TextDecoder) |
| 工具调用 | Message→OpenAI 格式(system/user/assistant+tool_calls/tool 四角色映射);响应 tool_calls 反序列化(arguments JSON 字符串→对象,坏 JSON 容错为 {}) |
| 重试 | 指数退避(1s/2s/4s,默认 3 次) |
| token 追踪 | usage.total_tokens 累积 → `total_tokens`/`callCount` 属性;经 LlmResponse.total_tokens 上报引擎 → `llm_usage` 事件 |

依赖:Python **零**(stdlib urllib);Java 零(java.net.http);TS 零(原生 fetch,Node 18+)。

## 测试与打包

| | Java | Python | TypeScript |
|---|---|---|---|
| 测试 | JUnit 5(`mvn test`,22 个) | unittest 零依赖(17 个) | node:test(15 个) |
| 测试策略 | 进程内假基座(ServerSocket+hello_ack+测试逻辑)验证握手能力/并发/取消/流式/增量重建/控制连接形状 | 同左 | 同左 |
| 分发 | Maven(内嵌基座:路线图) | wheel(`python setup.py bdist_wheel`,构建时 cargo 编译内嵌 `agentkit/bin/`) | npm(路线图) |

Python wheel 安装后 `AgentKit` 经 `_find_embedded_base()` 自动发现内嵌二进制——用户全程无需 Rust 工具链。
