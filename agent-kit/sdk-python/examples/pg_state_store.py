"""PostgreSQL StateStore 扩展示例（R17）。

把检查点（RunState JSON）与会话草稿区存进 PostgreSQL——以 **state_store 槽位扩展**
的方式接入，内核零改动、零 PG 依赖（驱动只在示例侧引入）。语义与内置后端一致：
错误透传（保存失败使该 run Failed），检查点为整状态 JSON（JSONB 存储）。

用法：
    # 1. 起 PG 与 schema
    docker run -d --name agentkit-pg -e POSTGRES_PASSWORD=pg -p 5432:5432 postgres:16-alpine
    psql 或任意客户端执行本文件顶部 DDL（见 SCHEMA）
    # 2. 安装驱动
    pip install psycopg2-binary
    # 3. 运行（本进程作为插件宿主，同时是应用入口）
    python3 examples/pg_state_store.py "帮我总结这段文本"

说明：
- 内核侧仍会在 AGENT_KIT_STATE_DIR 维护本地 sqlite 事件日志/run_index/blob 引用日志
  （远端 state_store 的可观测与 GC 能力不受影响，见 docs/engineering/design/state-observability-runtime.md）。
- 这是**示例**而非内核内置：生产使用请按需加连接池、重试与凭证管理。
"""

from __future__ import annotations

import json
import os
import sys
import threading

from agentkit import AgentKit, PluginRuntime
from agentkit.models import LlmResponse, Message, Role
from agentkit.spi import LlmProvider, StateStore

SCHEMA = """
CREATE TABLE IF NOT EXISTS agentkit_runs (
    run_id     TEXT PRIMARY KEY,
    state      JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS agentkit_scratch (
    session_id TEXT PRIMARY KEY,
    scratch    JSONB NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
"""


def _load_jsonb(value):
    """psycopg2 默认把 json/jsonb 反序列化成 Python dict/list；手工驱动的
    text 结果也可能是 str——两种形状都要兼容（否则 json.loads(dict) 直接 TypeError）。"""
    if value is None:
        return None
    if isinstance(value, (dict, list)):
        return value
    return json.loads(value)


class PgStateStore(StateStore):
    """检查点/草稿区落 PostgreSQL（JSONB 整值覆盖写，无增量）。

    事务边界：单语句自动提交（autocommit）——检查点保存是幂等的整值覆盖，
    内核按"最后一次成功保存"恢复。
    """

    def __init__(self, dsn: str) -> None:
        try:
            import psycopg2  # 可选依赖：pip install psycopg2-binary
        except ImportError as e:  # pragma: no cover
            raise SystemExit("缺少驱动：pip install psycopg2-binary") from e
        self._psycopg2 = psycopg2
        self._dsn = dsn
        self._lock = threading.Lock()
        self._conn = None
        self._connect_locked()
        with self._conn.cursor() as cur:
            cur.execute(SCHEMA)

    def _connect_locked(self) -> None:
        if self._conn is not None:
            try:
                self._conn.close()
            except Exception:
                pass
        self._conn = self._psycopg2.connect(self._dsn)
        self._conn.autocommit = True

    def _exec(self, fn):
        """在互斥锁内执行数据库操作，连接断开时自动重连并重试一次（保证 PluginRuntime 多线程安全）。"""
        with self._lock:
            for attempt in range(2):
                if self._conn is None or getattr(self._conn, "closed", 0):
                    self._connect_locked()
                try:
                    return fn(self._conn)
                except (self._psycopg2.OperationalError, self._psycopg2.InterfaceError):
                    if attempt == 1:
                        raise
                    self._connect_locked()

    def save_run(self, state: dict) -> None:
        payload = json.dumps(state)
        def _run(conn):
            with conn.cursor() as cur:
                cur.execute(
                    "INSERT INTO agentkit_runs (run_id, state) VALUES (%s, %s) "
                    "ON CONFLICT (run_id) DO UPDATE SET state = EXCLUDED.state, updated_at = now()",
                    (state["run_id"], payload),
                )
        self._exec(_run)

    def load_run(self, run_id: str) -> dict | None:
        def _run(conn):
            with conn.cursor() as cur:
                cur.execute("SELECT state FROM agentkit_runs WHERE run_id = %s", (run_id,))
                row = cur.fetchone()
            return _load_jsonb(row[0]) if row else None
        return self._exec(_run)

    def save_scratch(self, session_id: str, scratch: dict) -> None:
        payload = json.dumps(scratch)
        def _run(conn):
            with conn.cursor() as cur:
                cur.execute(
                    "INSERT INTO agentkit_scratch (session_id, scratch) VALUES (%s, %s) "
                    "ON CONFLICT (session_id) DO UPDATE SET scratch = EXCLUDED.scratch, updated_at = now()",
                    (session_id, payload),
                )
        self._exec(_run)

    def load_scratch(self, session_id: str) -> dict | None:
        def _run(conn):
            with conn.cursor() as cur:
                cur.execute("SELECT scratch FROM agentkit_scratch WHERE session_id = %s", (session_id,))
                row = cur.fetchone()
            return _load_jsonb(row[0]) if row else None
        return self._exec(_run)


class EchoLlm(LlmProvider):
    """确定性回显（与内核内置 echo 同语义）——示例无需真实模型即可端到端跑通。"""

    def name(self) -> str:
        return "pg-example-echo"

    def complete(self, ctx, request) -> LlmResponse:
        last = request.messages[-1].content if request.messages else ""
        return LlmResponse(message=Message(role=Role.ASSISTANT, content=f"pg-echo: {last}"))


def main() -> None:
    dsn = os.environ.get("PG_DSN", "postgresql://postgres:pg@127.0.0.1:5432/postgres")
    manifest = os.environ.get("AGENT_KIT_MANIFEST", "manifest.pg-state-store.json")
    prompt = " ".join(sys.argv[1:]) or "hello from pg example"

    plugin = PluginRuntime("pg-store", llm=EchoLlm(), state_store=PgStateStore(dsn))
    with AgentKit(manifest=manifest, plugin=plugin).start() as kit:
        result = kit.run(prompt)
        print("status:", result.status)
        print("answer:", result.answer)
        # 检查点已落 PG——重启基座后仍可经 inspect --session（run_index）寻址
        print("run_id:", result.run_id)


if __name__ == "__main__":
    main()
