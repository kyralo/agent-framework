"""PostgreSQL StateStore 扩展示例的真实 PG 集成测试（可选）。

仅当环境变量 PG_DSN 指向可用 PostgreSQL 且已安装 psycopg2 时执行；
否则整类跳过（CI/本地默认跳过，PG 验证由 docker 环境或手动执行）。

    PG_DSN=postgresql://postgres:pg@127.0.0.1:5432/postgres \
      python3 -m unittest tests.test_pg_state_store
"""
import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "examples"))

DSN = os.environ.get("PG_DSN")
try:
    import psycopg2  # noqa: F401
    HAS_DRIVER = True
except ImportError:
    HAS_DRIVER = False

REASON = "需要 PG_DSN 环境变量与 psycopg2（pip install psycopg2-binary）"


class JsonbShapeTest(unittest.TestCase):
    """不依赖 PG/驱动的形状兼容测试：psycopg2 可能返回 dict/list（自动反序列化），
    也可能返回 str（手工驱动）——两种都必须能读。"""

    def test_load_jsonb_accepts_both_shapes(self) -> None:
        from pg_state_store import _load_jsonb

        self.assertEqual(_load_jsonb('{"a": 1}'), {"a": 1})
        self.assertEqual(_load_jsonb({"a": 1}), {"a": 1})
        self.assertEqual(_load_jsonb("[1, 2]"), [1, 2])
        self.assertEqual(_load_jsonb([1, 2]), [1, 2])
        self.assertIsNone(_load_jsonb(None))


@unittest.skipUnless(DSN and HAS_DRIVER, REASON)
class PgStateStoreRoundTripTest(unittest.TestCase):
    def setUp(self) -> None:
        from pg_state_store import PgStateStore  # 示例模块
        self.store = PgStateStore(DSN)
        self.run_id = "r-pg-test-1"
        self.session_id = "s-pg-test-1"

    def tearDown(self) -> None:
        with self.store._conn.cursor() as cur:  # noqa: SLF001
            cur.execute("DELETE FROM agentkit_runs WHERE run_id = %s", (self.run_id,))
            cur.execute("DELETE FROM agentkit_scratch WHERE session_id = %s", (self.session_id,))

    def test_checkpoint_and_scratch_round_trip(self) -> None:
        state = {"run_id": self.run_id, "status": "finished", "steps": 3,
                 "messages": [{"role": "user", "content": "hello"}]}
        self.store.save_run(state)
        self.assertEqual(self.store.load_run(self.run_id), state)
        self.assertIsNone(self.store.load_run("r-pg-test-missing"))

        scratch = {"notes": ["a", "b"]}
        self.store.save_scratch(self.session_id, scratch)
        self.assertEqual(self.store.load_scratch(self.session_id), scratch)
        self.assertIsNone(self.store.load_scratch("s-pg-test-missing"))


if __name__ == "__main__":
    unittest.main()
