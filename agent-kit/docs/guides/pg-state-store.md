# PostgreSQL StateStore 扩展示例

> 把检查点（RunState）与会话草稿区存进 PostgreSQL——以 **state_store 槽位扩展**接入，
> 内核零改动、零 PG 依赖（驱动只在示例侧引入）。代码：`sdk-python/examples/pg_state_store.py`。

## 语义与边界

- **错误透传**：保存失败会使该 run Failed（fail-closed，见 [interfaces](../reference/interfaces.md)）——
  扩展侧需自行保证可用性（连接池/重试）。
- **整状态覆盖写**：检查点是完整 RunState JSON（JSONB 存储），按 `run_id` 幂等 upsert——
  内核按"最后一次成功保存"恢复；消息级增量化是内置 file/sqlite 后端的优化，本示例不做。
- **内核侧可观测不受影响**：远端 state_store 时内核仍在 `AGENT_KIT_STATE_DIR` 维护本地
  sqlite 事件日志/run_index/blob 引用日志——`inspect`/`attribute` 可用，blob GC 经 journal + TTL 执行
  （见 [state-observability-runtime](../engineering/design/state-observability-runtime.md)）。
- **示例而非内核内置**：生产使用请按需加连接池、重试、凭证管理与租户隔离。

## 运行步骤

```bash
# 1. 起 PostgreSQL 并建表（DDL 也在示例文件顶部）
docker run -d --name agentkit-pg -e POSTGRES_PASSWORD=pg -p 5432:5432 postgres:16-alpine
psql "postgresql://postgres:pg@127.0.0.1:5432/postgres" -c "
CREATE TABLE IF NOT EXISTS agentkit_runs (
    run_id     TEXT PRIMARY KEY,
    state      JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS agentkit_scratch (
    session_id TEXT PRIMARY KEY,
    scratch    JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);"

# 2. 驱动（可选依赖，不进 SDK 核心——保持 sdk-python 零依赖）
pip install psycopg2-binary

# 3. 运行（本进程既是插件宿主也是应用入口）
cd sdk-python
python3 examples/pg_state_store.py "帮我总结这段文本"
```

## 验证数据落了 PG

```sql
SELECT run_id, state->>'status' AS status, jsonb_typeof(state) FROM agentkit_runs ORDER BY updated_at DESC LIMIT 5;
SELECT session_id FROM agentkit_scratch;
```

重启基座（再次运行示例）后，同一 run 仍可经 `agent-kit inspect --session <id>`（run_index）
寻址；挂起/恢复走 `resume_token` 时检查点从 PG 加载。
