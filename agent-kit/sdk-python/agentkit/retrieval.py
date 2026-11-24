"""稠密检索扩展接口（示例级，零依赖）。

内核内置 RAG 是词法混合检索（TF-IDF 余弦 + BM25 + RRF）。需要语义检索时，
不需要改内核：实现 `Embedder`（OpenAI/本地模型/Ollama 均可），用
`EmbeddingIndex` 建索引，再把 `KnowledgeAddTool` / `KnowledgeSearchTool`
作为普通 Tool 注册到 `tools` 槽位即可。

    from agentkit.retrieval import EmbeddingIndex, LocalHashingEmbedder, make_tools
    index = EmbeddingIndex(LocalHashingEmbedder())
    tools = make_tools(index)          # kb_add / kb_search
    PluginRuntime("app", tools=tools)

注意：`LocalHashingEmbedder` 只用于演示与测试（哈希词袋，不含语义）；
生产请用真实 embedding API，并自行处理限流/重试/维度变更后的重建索引。
"""
from __future__ import annotations

import hashlib
import math
import threading
from typing import Any, Dict, List, Protocol, Sequence, Tuple

from agentkit.models import CallContext, ToolResult, ToolSpec
from agentkit.spi import Tool


class Embedder(Protocol):
    """把文本批量转成等长向量；实现方决定维度与模型。"""

    def embed(self, texts: Sequence[str]) -> List[List[float]]:
        ...


class LocalHashingEmbedder:
    """确定性哈希词袋（仅演示/测试）：同词同向量，无同义词语义。"""

    def __init__(self, dim: int = 256):
        if dim <= 0:
            raise ValueError("dim must be > 0")
        self.dim = dim

    def embed(self, texts: Sequence[str]) -> List[List[float]]:
        out: List[List[float]] = []
        for text in texts:
            vec = [0.0] * self.dim
            for token in text.lower().split():
                h = int.from_bytes(hashlib.sha256(token.encode("utf-8")).digest()[:8], "big")
                idx = h % self.dim
                sign = 1.0 if (h >> 63) & 1 else -1.0
                vec[idx] += sign
            norm = math.sqrt(sum(v * v for v in vec))
            out.append([v / norm for v in vec] if norm > 0 else vec)
        return out


def _cosine(a: List[float], b: List[float]) -> float:
    if len(a) != len(b):
        return 0.0
    dot = sum(x * y for x, y in zip(a, b))
    na = math.sqrt(sum(x * x for x in a))
    nb = math.sqrt(sum(y * y for y in b))
    return dot / (na * nb) if na > 0 and nb > 0 else 0.0


class EmbeddingIndex:
    """线程安全的内存向量索引（示例；生产可替换为 pgvector/FAISS）。"""

    def __init__(self, embedder: Embedder):
        self.embedder = embedder
        self._items: List[Tuple[str, str, List[float]]] = []
        self._lock = threading.Lock()

    def add(self, text: str, doc_id: str = "") -> str:
        vector = self.embedder.embed([text])[0]
        with self._lock:
            doc_id = doc_id or f"doc-{len(self._items) + 1}"
            self._items.append((doc_id, text, vector))
        return doc_id

    def search(self, query: str, top_k: int = 3) -> List[Tuple[str, str, float]]:
        qvec = self.embedder.embed([query])[0]
        with self._lock:
            scored = [(doc_id, text, _cosine(qvec, vec)) for doc_id, text, vec in self._items]
        scored.sort(key=lambda x: x[2], reverse=True)
        return [item for item in scored[:max(1, top_k)] if item[2] > 0]


class KnowledgeAddTool(Tool):
    def __init__(self, index: EmbeddingIndex):
        self.index = index

    def spec(self) -> ToolSpec:
        return ToolSpec(
            name="kb_add",
            description="Add a document to the semantic knowledge base",
            parameters={"type": "object", "properties": {"text": {"type": "string"}},
                        "required": ["text"]},
            side_effect="write",
        )

    def invoke(self, ctx: CallContext, args: Dict[str, Any]) -> ToolResult:
        args = args or {}
        text = args.get("text")
        if not isinstance(text, str) or not text.strip():
            return ToolResult(content="kb_add requires non-empty 'text'", is_error=True)
        doc_id = self.index.add(text)
        return ToolResult(content=f"added {doc_id}")


class KnowledgeSearchTool(Tool):
    def __init__(self, index: EmbeddingIndex):
        self.index = index

    def spec(self) -> ToolSpec:
        return ToolSpec(
            name="kb_search",
            description="Semantic search over the knowledge base",
            parameters={"type": "object", "properties": {
                "query": {"type": "string"},
                "top_k": {"type": "integer", "default": 3},
            }, "required": ["query"]},
            side_effect="read",
        )

    def invoke(self, ctx: CallContext, args: Dict[str, Any]) -> ToolResult:
        args = args or {}
        query = args.get("query")
        if not isinstance(query, str) or not query.strip():
            return ToolResult(content="kb_search requires non-empty 'query'", is_error=True)
        top_k = int(args.get("top_k") or 3)
        hits = self.index.search(query, top_k)
        if not hits:
            return ToolResult(content="(no matches)")
        return ToolResult(content="\n".join(f"{doc_id}\t{score:.3f}\t{text}" for doc_id, text, score in hits))


def make_tools(index: EmbeddingIndex) -> List[Tool]:
    """便捷入口：返回可直接传给 PluginRuntime(tools=[...]) 的两个工具。"""
    return [KnowledgeAddTool(index), KnowledgeSearchTool(index)]
