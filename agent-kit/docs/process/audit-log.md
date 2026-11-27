# 过程记录：评估 → 修复时间线

> 本文是**过程文档**：记录项目工业化过程中的评估结论与修复轨迹，供回溯"为什么改成现在这样"。
> 设计意图见 [planning](../planning/design-decisions.md)，当前能力见 [feature-matrix](../product/feature-matrix.md)。

## R0 · 初始生产就绪审计

**评估**（三风险）：① 槽位 `wired:false` 与实际不符；② 协作式超时缺失；③ 默认内存态/无 TLS/无沙箱未如实声明。

**修复**：11 槽位全部接通（远端代理 + 三语言 SDK）；本地工具硬超时；默认值如实声明 + runbook 承诺。

## R1–R4 · 功能缺失多轮评估与修复（摘要）

每轮"评估缺失 → 执行修复"沉淀的能力（详见各设计文档）：

- 沙箱从 no-op → `run_command` + coding git 沙箱路由 + sh_quote 注入防御
- 异步 delegate：child_run_id / 注册表上限 / handle 级取消 / RAII 计数 / spawn 失败回退
- 团队黑板：私有收件箱 / CAS / 写入锁 / 板满仍可定向投递
- 每 profile 模型路由：命名模型 + `builtin` 保留名 + 装配期回退 WARNING
- 评测三层（运行门 / CLI / SDK evaluate）+ judge 回调 + parity
- SQLite 锁竞争修复（busy_timeout + 重试 + env 用例隔离）
- 文档契约测试（docs_it）建立

## R5 · 提交评审（v6 系列）

**发现**：P0 取消 Arc 不配对（cancel 死代码）；P0 Python evaluate 挂在 `unittest.main()` 之后（死测试 + 错误期望值）；P1 Java profile 不透传 / team_note schema 缺 `to` / 空板吞收件箱 / `cd` 路径注入 / 沙箱日志失实；P2 MCP 日志污染、args 元素未校验、收件箱并发覆盖等。

**修复**：全部落地；新增回归测试（含变异验证）。

## R6 · 修复批次评审（嵌套取消）

**发现**：
- **P1** `Budget.with_cancel` 替换语义——嵌套异步委派取消不沿树传播。
- **P2** `profile.llm="builtin"` 文档承诺未实现；Java judge 异常炸整批；测试有效性（时序赛跑 / 全局计数并行污染 / sh_quote 未测调用点 / profile 透传未断言 / Py 测试类位置）。

**修复**：`cancels: Vec` 组合标记（**变异验证**：改回旧语义测试精确失败）+ `WaitForHandle` 会合 + 闩锁去时序化；builtin 显式路由；Java try/catch + 默认 profile；Py/TS/Java profile 透传断言；finish 双通道判定；spawn 失败回退；广播板入锁；TODO/README/multi-agent 文档同步。

**提交事故与纠正**：amend 已推送的 v6 导致本地/远端分叉——回退到已发布提交、优化作为新提交叠加；确立"已推送不 amend"纪律（记入 [ci-cd](../engineering/ci-cd.md)）。

## R7 · 语义对齐评审

**发现**：Java `exact:` 多 trim 期望值；TS 缺省 contains 用未 trim 输出 + verify 不可达 judge 分支；Java `how` 按第一个冒号伪报前缀；spawn 失败路径无测试；`profile.llm="builtin"` 保留名可被扩展声明（死配置）；板满不能定向投递（行为未固定）；钩子 API 泄漏到 release。

**修复**：三语言空白语义对齐内核（`evaluateWhitespaceSemanticsMatchKernelAndOtherSdks` 四条断言）；Java `Verdict(pass, how)` 按实际匹配前缀；TS 清理死分支；`FORCE_SPAWN_FAILURE` 测试钩子（先 debug_assertions，后升级为 `test-hooks` feature + `#[must_use]` guard）；manifest 拒绝保留名；`targeted_delivery_works_when_board_is_full`；闩锁限时失败标志。

## R8 · 文档与 CI 收口

- CI 双 feature 组合门禁（test + clippy 各两步）。
- `test-hooks` 升级为显式 Cargo feature（默认关，发布边界写入 Cargo.toml 注释）。
- 本文档集建立：product / planning / engineering / process 四区。

## 验证基线演进

| 时点 | Rust | Python | TS | Java |
|---|---|---|---|---|
| R5 前 | 222 | 22 | 23 | 29 |
| R6 后 | 226+5i | 24 | 23 | 32 |
| R7 后 | 229+5i | 25 | 24 | 34 |
| R8 后 | 234 声明 / 229 实跑（+5i bench） | 25 | 24 | 34 |
| R9 后 | 235 声明 / 230 实跑（+5i bench；docs_it 7） | 25 | 24 | 34 |
| R10 后 | 238 声明 / 233 实跑（+5i bench；workdir/metrics_port/child_run_id 落地） | 25 | 24 | 34 |
| R11 后 | 239 声明 / 234 实跑（+5i bench；run_command 工作区 cd 落地） | 25 | 24 | 34 |
| R12 后 | 242 声明 / 237 实跑（+5i bench；RunRegistry + agent.list_runs + 收件箱自动投递 + 三语言 listRuns） | 26 | 25 | 35 |
| R13 后 | 遗留项功能全部落地：workdir per-Runtime、symlink 防护、全槽位熔断、blob GC、委派持久化恢复、budget_grant、typed channels、--judge-profile、TLS+多令牌（Rust 246 声明/241 实跑 with test-tls） | 26 | 25 | 35 |
| R15 后 | 正确性修复：握手后清除 10s 读超时（慢响应/空闲连接不再误断，含变异验证）、git_diff ref 选项注入防御、悬空 symlink 逃逸拒绝、code_search 符号链接/超大文件防护、5 处 UTF-8 边界 panic（truncate_utf8）、TLS 配置 fail-closed、沙箱 >64KB 输出死锁（并发排水）、TS 握手超时对齐基座；文档全面回写（Rust 262 声明/257 实跑 with test-tls） | 26 | 25 | 35 |
| R16 后 | 生产化闭环：**blob GC journal 全后端接线（修复 file/remote 重启后启动 GC 误删全部溢盘文件的数据丢失，变异验证）+ 空日志保护 + 周期回收**、事件日志/run_index 与检查点后端解耦（inspect --session 全后端可用）、审计日志（JSONL+滚动）、检查点版本化、有界输出（read_bounded，防 OOM）、/healthz + 指标绑定告警/REQUIRED、docs_it 新增事件名/控制方法表断言（立即抓到 INTEGRATION.md 漏改）（Rust 274 声明/269 实跑 with test-tls） | 26 | 25 | 35 |
| R16.1 后 | R16 收尾五项：run_index 随检查点同步（状态/步数准确）、blob_refs 行修剪（防日志库膨胀）、审计日志父目录自动创建、Docker 健康检查与指标端口耦合文档化、journal 写失败告警 + GC 健康守卫（保守跳过删除）（Rust 277 声明/272 实跑 with test-tls；验证期间观察到一次未复现的 pipeline_it 单测失败——R17 定位为时序预算过紧并修复） | 26 | 25 | 35 |
| R16.2 后 | Docker 交付链路修复（评估发现：Dockerfile COPY 错误构建即失败、compose 挂载带 required 插件的清单 crash loop、端口无认证暴露、Prometheus 抓不到指标）：Dockerfile/.dockerignore 修正、compose 重写（token 必填 + TLS 证书挂载——网络访问模型、metrics 仅内部网络、移除未接线 PG）、AGENT_KIT_METRICS_BIND、CI docker 冒烟；R16.3 硬化：journal 守卫锁存到重启、run_index 保留期、审计失败计数告警（Rust 278 声明/273 实跑 with test-tls） | 26 | 25 | 35 |
| R24 后（当前） | 评估修复 P0：**文档真相**（根 README / agent-kit README 重写，测试基线 313/308，e2e 13，TLS 注释与 known-limitations 校正）；**真实 Provider 烟测**（`scripts/provider_smoke.py` ops/coding + `examples/eval/real-tasks.json` + 验证文档；mock 管线通过，真实 Provider 待有 key 环境执行）；**TLS 拆分 spike**（独立 I/O driver：6×250ms 并发 252ms，串行 1.5s，验证 TLS 多路复用可行；生产化集成/跨平台 poll/重连待后续）；**事件日志缺失告警修正**（`truncated_since`：方向反了 + 空日志哨兵导致每次 run 后误报 wrapped）（Rust 313 声明/308 实跑 with test-tls；Python 37 / TS 26 / Java 37） | 37 | 26 | 37 |
| R23 后 | 审查修复：MCP HTTP loopback 判定改为 IP 解析（拒绝 `127.0.0.1.evil.com` 绕过）、bearer token CRLF 头注入拒绝、URL path CRLF/空白拒绝、JSON-RPC 响应 id 强制匹配、200/204 空响应通知兼容、connect_timeout 覆盖 TCP/TLS 建连、传输层二次鉴权；Java guardrail dispatch 空指针防护；`McpConfig` 日志 URL 去 query；新增注入/ID 不匹配/空通知测试（Rust 311 声明/306 实跑 with test-tls；Python 37 / TS 26 / Java 37） | 37 | 26 | 37 |
| R22 后 | 生态接入示例：Python 新增 Anthropic Messages API / Gemini generateContent 原生适配器（system/tool_use/tool_result/functionCall 映射、流式、零依赖 urllib）；稠密检索扩展接口（`Embedder` 协议 + 线程安全向量索引 + `kb_add`/`kb_search` 工具，零依赖 HashingEmbedder 仅演示）；文档明确内核 RAG 保持词法混合检索、语义检索经 tools 槽位接入；部署形态文档（Rust 薄模式 / SDK 子进程 / 长驻 serve / MCP HTTP，明确不做 FFI 嵌入）+ 功能图示槽位名同步（Python 37 / TS 26 / Java 37） | 37 | 26 | 37 |
| R21 后 | 一等公民 guardrails：新增第 12 个 policy 槽位（多实现 add、fail-closed、四阶段并行）——input 拒绝阻断开跑、llm_output 拒绝使 run Failed、tool_args/tool_result 拒绝转为工具错误结果；内置 `rules`（大小写不敏感拒绝子串、deny_tools、input/output 长度上限、stages 过滤），空配置零开销；远程 guardrail 代理超时/断路/未知 verdict 一律拒绝；三语言 SDK 新增 `Guardrail` SPI（握手声明 + check dispatch）；并行执行器用 scoped threads（一个拒绝即拒绝），单测含并行证伪、fail-closed；顺带修复并行工具测试的墙钟阈值 flake（改为最大并发计数）（Rust 308 声明/303 实跑 with test-tls；Python 31 / Java 37 / TS 26） | 31 | 26 | 37 |
| R20 后 | MCP 传输扩展：`tools.builtin = "mcp"` 新增 Streamable HTTP（2025-03-26）——POST JSON-RPC、JSON/SSE 响应（真正解 chunked，SSE 取匹配 id 的响应）、`Mcp-Session-Id` 与协商版本回传；每条请求独立连接（天然并发）；HTTPS 用 rustls + webpki 根 + 可选 `ca_pem`；非回环强制 https + `bearer_token_env`/Authorization，loopback 允许 http；`command` 与 `url` 二选一；JSON-RPC error 走传输错误而非假成功；单测覆盖 JSON/chunked/SSE/自定义 CA 握手 + 端到端注册调用；清单校验与文档同步（Rust 296 声明/291 实跑 with test-tls） | 30 | 26 | 36 |
| R19 后 | 可观测性：内置 `otlp` tracer——OTLP/HTTP JSON（`POST /v1/traces`）后台批量、非阻塞、队列满丢弃并告警；trace/span id 由 trace_id/run_id+call 信息经 SHA-256 派生；span 带 `agent_kit.*` 属性并对齐 GenAI 语义约定可见部分（`gen_ai.operation.name`/`gen_ai.provider.name`/`gen_ai.tool.name`，LLM span kind=CLIENT）；`OTEL_EXPORTER_OTLP_ENDPOINT` 自动启用（显式 builtin 优先）、`OTEL_SERVICE_NAME`/`OTEL_EXPORTER_OTLP_HEADERS`；仅 HTTP（HTTPS 由本地 collector 终止），导出失败不影响运行；docs_it 同步槽位内置表/分节（Rust 289 声明/284 实跑 with test-tls） | 30 | 26 | 36 |
| R18.3 后 | 生产前置：LICENSE（Apache-2.0）/NOTICE/CHANGELOG/THIRD_PARTY_LICENSES + 三语言包 license 元数据；SECURITY.md（支持版本/私密披露/SLA/部署假设/供应链）；依赖审计（cargo audit：rustls-pemfile 未维护 → rustls-pki-types PEM；rusqlite 0.31/libsqlite3-sys 0.28 → 0.41/0.39 修复 CVE-2026-119375；Docker rust 1.89）；备份/恢复 CLI（VACUUM INTO + blobs + SHA-256 + integrity_check）；发布签名 workflow（多平台二进制 + CycloneDX SBOM + cosign keyless + GHCR 镜像签名）；CI security job + workflow_dispatch + 备份/恢复文档（Rust 287 声明/282 实跑 with test-tls） | 30 | 26 | 36 |
| R18.2a 后 | 质量能力第一批：预算回收 budget_reclaim（budget_grant 逆操作——仅父、取回=min(请求,子剩余)、已结束可回收闲置剩余）+ delegate 结果可选验证 verify:{profile,expect}（PASS 协议复核，同步=父的子运行/异步=子的子运行消耗子预算，验证失败≠结果无效）+ 层 4 归档式逐轮摘要（丢弃段 git-log 式脉络行入 notes） | 28 | 26 | 36 |
| R18.1b 后 | 验证收口：CI 新增 python-pg job（postgres service + PG_DSN，roundtrip 真实执行）；Python TLS 插件测试升级为全调用（握手 → llm.complete 经 TLS dispatch 往返；发现协议无 request 工厂、服务线程异常需显式捕获）；死代码清理 update_run_index_status（run_index 由检查点权威维护） | 28 | 26 | 36 |
| R18.1 后 | 验证补齐：SDK TLS 插件握手三语言 E2E（openssl/node tls/keytool 各自生成自签名——keytool 拒绝空 keystore 文件、SSLSocket.close 等 close_notify 阻塞判定两处踩坑修复）、PG 示例可选集成测试（PG_DSN 存在才跑，roundtrip 断言）、in_memory 后端事件落盘轮询测试（异步队列端到端）、Dockerfile builder 显式装 build-essential/perl（ring/rusqlite bundled 的 C 工具链兜底）、PG 示例 Role 枚举 bug 修复、事件队列 try_send + run_index 权威源 + last_index 终态清理（R17.1）（Rust 285 声明/280 实跑 with test-tls；默认 276） | 28 | 26 | 36 |
| R17 后 | TLS 插件串行支持：PluginConn 双驱动（普通 TCP 多路复用不变；TLS/Boxed 串行——单在途、multiplex 降级 1、超时关连接、残留帧排干），SDK 三语言插件连接 tls/tlsInsecure 双端选项，TLS E2E（required 插件经 TLS 接入 + 串行复用同连接）；定位并修复 pipeline_it 超时测试 flake（两层：时序预算过紧 → 确定性断言 cancel 帧送达 + 3000ms/2500ms sanity；热路径同步 fsync → 事件持久化异步有界队列 + run_index 写去重）（Rust 279 声明/274 实跑 with test-tls） | 26 | 25 | 35 |

（i = ignored bench；数字为各轮全量回归实测，命令见 [ci-cd](../engineering/ci-cd.md)。）
