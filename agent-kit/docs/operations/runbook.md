# 运维手册

> 部署、监控、健康检查、优雅关停、评估与故障排查。
> 相关源码:`Dockerfile`、`docker-compose.yml`、`prometheus.yml`、`core/src/engine/{metrics,supervisor}.rs`。

## 部署

### Docker

```bash
# 一次性准备:自签名证书 + 口令
mkdir -p certs && openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout certs/key.pem -out certs/cert.pem -days 365 -subj "/CN=agent-kit"
export AGENT_KIT_TOKEN=$(openssl rand -hex 16)

docker compose up -d                          # 基座(TLS + token)
docker compose --profile monitoring up -d     # + Prometheus(内部网络) + Grafana(3300)
```

Dockerfile:Rust 多阶段构建(slim)→ 精简运行时;非 root 用户;`/healthz` 健康检查;资源限制(512M/2 CPU)。清单与证书经 volume 挂载,状态目录持久卷。

**网络访问模型**:控制端口发布到宿主机 = 有意暴露,握手必须 `AGENT_KIT_TOKEN`、传输必须 TLS(`AGENT_KIT_TLS_CERT/KEY`,配置无效时基座拒绝启动)。metrics 无认证,仅绑定容器内部网络(`AGENT_KIT_METRICS_BIND=0.0.0.0`)供 Prometheus 抓取,不发布到宿主机。compose 默认挂载 `manifest.minimal.json`——compose 内没有插件进程,自带清单不要声明 required 插件;入口 SDK 用 `token` + `tls`/`tls_insecure` 选项连入。

### 手动

```bash
(cd core && cargo build --release)
AGENT_KIT_METRICS_PORT=9090 agent-kit serve --manifest manifest.toml --listen 0.0.0.0:7878
```

Python wheel:`pip install agent-kit`(内嵌基座二进制,无需 Rust 工具链)。

## 监控

### Prometheus(设 `AGENT_KIT_METRICS_PORT`)

| 指标 | 类型 | 含义 |
|---|---|---|
| `agent_kit_runs_total / runs_failed_total / runs_suspended_total` | counter | 运行计数 |
| `agent_kit_llm_calls_total / llm_tokens_total` | counter | 模型调用与 token(成本) |
| `agent_kit_tool_calls_total / tool_errors_total` | counter | 工具调用与错误 |
| `agent_kit_events_published_total / pipeline_messages_total` | counter | 吞吐 |
| `agent_kit_connections_active / in_flight` | gauge | 活跃连接 / 在途运行 |

`GET /healthz` 返回 200——容器/K8s 探活用它（比 status 请求更轻）。指标端口绑定失败默认 WARNING（指标缺失可用）；`AGENT_KIT_METRICS_REQUIRED=1` 时基座启动失败（fail-closed）。注意 /healthz 与 /metrics 同端口——容器部署需保留指标端口（Dockerfile/compose 已配置）。

### 事件流

统一事件实时推送(`event` 帧)到控制连接,同时随 run 响应返回完整集合(15 种):`run_started/llm_delta/llm_responded/llm_usage/context_compressed/todo_updated/review_looped/eval_completed/delegate_started/tool_started/tool_finished/run_suspended/run_resumed/run_finished/run_failed`。

事件流/run_index 持久化在本地 sqlite(`AGENT_KIT_STATE_DIR/agent-kit.db`,任何检查点后端都可用)。事件经有界异步队列落盘——运行刚结束时 `inspect` 可能暂缺尾部事件(秒级最终一致);队列满(4096)丢新事件并告警,进程被强杀最多丢尾部;保留期 `AGENT_KIT_EVENT_RETENTION_DAYS`(缺省 30 天)。run_index 由每次检查点**同步**维护(状态/步数准确;事件线程不写),`inspect --session` 在检查点不在本地时回退 run_index。审计日志 `AGENT_KIT_AUDIT_LOG`(治理事件 JSONL 落盘 + 大小滚动,`AGENT_KIT_AUDIT_MAX_BYTES` 缺省 16MiB)。

### 日志

`AGENT_KIT_LOG_FORMAT=json` 输出结构化 JSON 行(接 ELK/Loki);缺省人类可读文本;stdout 只留 `AGENT_KIT_READY` 协议行。

## 备份与恢复

状态目录（`AGENT_KIT_STATE_DIR`）包含检查点库、检索库与 blobs。备份是**完整快照**：
SQLite 用 `VACUUM INTO` 生成事务一致副本，blobs 逐文件复制，并写 `backup.json`
（逐文件 SHA-256）。

```bash
# 备份（目标目录必须不存在或为空）
agent-kit backup --state-dir /var/lib/agentkit --out /backup/agentkit-$(date +%F)

# 恢复（先停止基座；目标目录为空，或显式 --force 覆盖快照内文件）
agent-kit restore --from /backup/agentkit-2026-11-15 --state-dir /var/lib/agentkit
```

- 恢复前会校验每个文件的大小与 SHA-256，恢复后对 SQLite 跑 `PRAGMA integrity_check`。
- `--force` 只覆盖快照内文件，**不会删除**目标目录里的其他文件；恢复前请停止基座。
- 备份范围仅状态目录；`AGENT_KIT_AUDIT_LOG` 若在目录外，需由部署层单独备份/采集。
- 建议定时备份 + 定期恢复演练；记录 RPO/RTO，并将备份放到与主机故障域隔离的存储。

## 健康检查与优雅关停


```python
kit.status()  # {"status":"ready|draining","in_flight":0,"events_total":42,"uptime_secs":300,"version":"0.1.0"}
```

- SIGTERM/SIGINT → `draining`(拒绝新任务,run 请求返回 `draining` 错误码)→ 等在途运行完成(30s 宽限,每 200ms 轮询打印)→ 干净退出
- **K8s 对接**:readiness 探 status;`draining` 即摘流;30s terminationGracePeriodSeconds
- 入口被 kill -9 → 基座 stdin 管道关闭 → 自动退出(无孤儿)

## 真实场景验证(本地无 API key 也能跑)

```bash
python3 scripts/real_scenario_test.py
```

启动本地 OpenAI 兼容 mock(真实 HTTP/SSE/function-calling 协议)走完整链路:SDK adapter → 基座 → RBAC 审批挂起/批准/拒绝 → RAG 检索 → file_write 落盘 → sqlite/rag/memory 三库持久化,20 项断言。接入真实模型只需替换 mock 为 OpenAI/Ollama 地址。

真实 Provider 的 ops / coding 烟测：

```bash
OPENAI_API_KEY=... python3 scripts/provider_smoke.py --provider openai --scenario all --strict
```

无 key 时用 mock 验证管线：

```bash
python3 scripts/mock_llm.py 18080 &
python3 scripts/provider_smoke.py --provider openai \
  --base-url http://127.0.0.1:18080/v1 --model mock-1 --scenario all --strict
```

完整验收口径与结果模板见 [真实模型验证](real-model-validation.md)。

## 评估

```bash
agent-kit eval --task-set tasks.json --k 5 --manifest manifest.eval.json
```

任务集:`{"tasks":[{"name":"...", "input":"...", "expect":"子串|exact:|starts:|ends:|judge:<评判标准>", "profile":"default"}]}`(顶层裸数组也可;格式详见 [integration.md](../getting-started/integration.md))。输出 **Pass@k**(至少一次通过,能力上限)与 **Pass^k**(连续全对,业务可靠性——p=0.6 时 Pass@5≈99% 但 Pass^5 仅 7.8%)及平均步数/总 tokens。`judge:` 前缀经当前模型层判分——echo 内置下开放式任务无法通过,接真实模型层后才有意义;judge 复用被评模型(自评偏差,已知限制)。optional 插件未接入时 eval 会打 WARNING(评的是内置降级);副作用任务加 `--approve`,CI 加 `--json`,跑批加 `--state-dir` 隔离状态目录。副作用操作应在可回滚环境采样,不能"重试直到成功"。

## 故障排查

| 症状 | 排查 |
|---|---|
| 启动报 base binary not found | 传 `base=` / 设 `AGENT_KIT_BASE` / pip 装 wheel(自动发现) |
| 工具总被拒 | 清单 roles + profile/run roles;被 Deny 的工具对模型不可见 |
| 运行总挂起 | 写副作用默认 ask——入口 `resume(token, approve)` 或给角色 allow |
| 为什么失败 | `agent-kit attribute --run <id>`(sqlite 启用时回放轨迹,定位**首个**偏离步骤——后续错误往往是连锁反应) |
| 上下文成本高 | 确认 `context_budget`/`result_ref_bytes` 生效;看 `llm_usage` 事件与 `llm_tokens_total` |
| 事件丢失告警 | 日志搜 "event log wrapped"——超 16K 环绕;高吞吐场景降低订阅处理耗时 |
| 插件持续失败 | 断路器打开(滑动窗口失败率 ≥60%);查插件日志,30s 后半开探测自动恢复 |

## CLI 速查

```bash
agent-kit validate --manifest m.json      # 清单校验(一次性报全部问题)
agent-kit serve/listen|eval/attribute/inspect/run
```
