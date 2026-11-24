"""稠密检索扩展示例：Embedder 可替换 + 索引/工具行为。"""
import math
import unittest

from agentkit.models import CallContext
from agentkit.retrieval import EmbeddingIndex, KnowledgeAddTool, KnowledgeSearchTool, LocalHashingEmbedder


class SynonymEmbedder:
    """测试用 2 维向量：cat/feline 近邻，car 正交。"""

    TABLE = {
        "cat": [1.0, 0.0],
        "feline": [0.9, 0.1],
        "car": [0.0, 1.0],
    }

    def embed(self, texts):
        out = []
        for text in texts:
            vec = self.TABLE.get(text.lower().strip(), [0.0, 0.0])
            norm = math.sqrt(sum(v * v for v in vec))
            out.append([v / norm for v in vec] if norm else vec)
        return out


class EmbeddingRetrievalTest(unittest.TestCase):
    def test_semantic_hit_and_tool_contract(self):
        index = EmbeddingIndex(SynonymEmbedder())
        add = KnowledgeAddTool(index)
        search = KnowledgeSearchTool(index)
        ctx = CallContext("t", "r", "")
        self.assertFalse(add.invoke(ctx, {"text": "cat"}).is_error)
        self.assertFalse(add.invoke(ctx, {"text": "car"}).is_error)
        hits = search.invoke(ctx, {"query": "feline", "top_k": 1})
        self.assertFalse(hits.is_error)
        self.assertIn("cat", hits.content)
        self.assertNotIn("car", hits.content)
        self.assertTrue(search.invoke(ctx, {"query": ""}).is_error)

    def test_hashing_embedder_is_deterministic_and_normalized(self):
        e = LocalHashingEmbedder(dim=16)
        a = e.embed(["hello world"])[0]
        b = e.embed(["hello world"])[0]
        self.assertEqual(a, b)
        self.assertAlmostEqual(math.sqrt(sum(v * v for v in a)), 1.0, places=6)


if __name__ == "__main__":
    unittest.main()
