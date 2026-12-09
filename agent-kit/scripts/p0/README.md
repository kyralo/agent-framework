# P0 混沌演练与基线

真实进程级演练：每个脚本都拉起 `agent-kit serve` + Python 插件 + 控制客户端，
所有 state/work 目录在临时目录中，结束自动清理。用于 Phase 0 的 P0-3/P0-4 验收。

## 一键运行

```bash
# release（推荐；缺失会自动构建）
scripts/p0/run_all.sh

# debug
scripts/p0/run_all.sh --debug
```

需要：Python 3.8+、已构建的 Rust 基座（`cargo build --release`）、`openssl`（TLS 组）。

## 单项运行

```bash
python3 scripts/p0/kill9_resume.py --base core/target/release/agent-kit
python3 scripts/p0/control_blip_15s.py --base core/target/release/agent-kit
python3 scripts/p0/p0_baseline.py --base core/target/release/agent-kit [--skip-tls] [--json]
```

## 案例与验收

### `kill9_resume.py` — P0-3 崩溃恢复

1. 写工具 `save_note` 触发 RBAC 审批，run 挂起（工具尚未执行）；
2. `SIGKILL` 基座（无优雅关停）；
3. 同 state dir 重启基座；
4. `agent.resume` 批准，检查点加载，工具恰好执行一次。

通过标志：`kill -9 recovery: PASS`，`tool_calls=1`，note 文件只有一行。

### `control_blip_15s.py` — P0-3 控制链路闪断

拓扑：`ControlClient → TCP Proxy（可切断）→ 基座`；插件链路直连基座。

1. 模型调用在途（默认 20s 延迟）；
2. 代理切断控制链路并拒绝新连接 15s；
3. 恢复后 SDK 指数退避重连，用原请求 id + payload 重放；
4. 运行只执行一次，拿到原结果。

通过标志：`15s control blip: PASS`，`llm_calls=1`。基座宽限期默认 30s
（`AGENT_KIT_CONTROL_GRACE_MS`），覆盖 15s 中断。

### `p0_baseline.py` — P0-4 四组基线

| 案例 | 口径 |
|---|---|
| `concurrency_64_plain` | 单控制连接上 64 个并发 `agent.run`，5ms 模型延迟 |
| `concurrency_64_tls` | 同上，基座/插件/控制全部 TLS（自签名） |
| `payload_10mb_blob` | 工具返回 10MiB，`result_ref_bytes=65536`；验证第二次模型调用不再内联大载荷 |
| `control_disconnect_1s` | 代理切断 1s，测量恢复耗时与是否重复执行 |

输出：默认打印 markdown 表；`--json` 输出 JSON 数组，便于入库对比。
数字随机器/构建变化；`--base` 用 release 构建可比性最好。

## 说明与边界

- 15s 闪断用用户态 TCP 代理模拟，不需要 root/iptables；插件链路不受影响，
  因此测的是“控制面恢复”，不是“插件进程崩溃”。
- `kill -9` 后基座内存中的 RunRegistry 丢失；恢复依赖 sqlite 检查点与
  `resume_token`，不是热备。
- 64 并发是单连接多路复用，不是 64 条连接；包含 Python SDK/插件开销，
  不是纯内核微基准（内核微基准见 `core/tests/bench.rs`）。
- TLS 客户端使用 Python `ssl`；生产严格并发 + TLS 场景可参考
  `known-limitations.md` 中 Python ControlClient 的 SSL 读写说明。
