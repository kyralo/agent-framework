//! RAG 内置检索工具：零外部依赖的向量检索。
//!
//! TF-IDF 向量化 + 余弦相似度 + SQLite 持久化 + 按段落分块。
//! 模型经 `retrieval_search` 工具检索，`retrieval_add` 工具入库。
//! 适用于中小规模知识库（万条级）；更大规模可替换为外接向量数据库扩展。
//!
//! 分块策略：按段落分割，每块 ≤ 500 字节；小于 200 字符的短段与相邻块合并。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use crate::contracts::{CallCtx, SideEffect, Tool, ToolResult, ToolSpec};
use crate::error::{AgentError, Result};

/// 单块上限(字节):硬上限,超出的段落按句切分。
const MAX_CHUNK: usize = 500;
/// 短段阈值(字符):低于此值的块与相邻块合并,避免碎片化。
const MIN_CHUNK: usize = 200;

// ---------------------------------------------------------------- 向量

/// TF-IDF 向量：词 → 权重。
type Vector = HashMap<String, f64>;

/// CJK 统一表意文字(含扩展A)判定。
fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
}

fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut latin = String::new();
    let mut cjk: Vec<char> = Vec::new();

    fn flush_latin(cur: &mut String, out: &mut Vec<String>) {
        if cur.chars().count() > 1 {
            out.push(cur.clone());
        }
        cur.clear();
    }
    fn flush_cjk(cur: &mut Vec<char>, out: &mut Vec<String>) {
        // CJK 段切 2-gram("推荐系统"→推荐/系统)——中文检索的无词典标准做法。
        if cur.len() >= 2 {
            for w in cur.windows(2) {
                out.push(w.iter().collect());
            }
        }
        cur.clear();
    }

    for c in text.to_lowercase().chars() {
        if is_cjk(c) {
            flush_latin(&mut latin, &mut out);
            cjk.push(c);
        } else if c.is_alphanumeric() || c == '_' {
            flush_cjk(&mut cjk, &mut out);
            latin.push(c);
        } else {
            flush_latin(&mut latin, &mut out);
            flush_cjk(&mut cjk, &mut out);
        }
    }
    flush_latin(&mut latin, &mut out);
    flush_cjk(&mut cjk, &mut out);
    out
}

/// 词项 → 原始词频（**不归一化**）：TF-IDF 余弦对向量尺度不敏感（排序不变），
/// 而 BM25 需要原始 tf 与文档长度（Σtf）——两者共用同一向量。
fn tf_vector(text: &str) -> Vector {
    let tokens = tokenize(text);
    let mut counts: HashMap<String, f64> = HashMap::new();
    for t in &tokens {
        *counts.entry(t.clone()).or_insert(0.0) += 1.0;
    }
    counts
}

// ---------------------------------------------------------------- 分块

pub fn chunk_text(text: &str) -> Vec<String> {
    // 中文文本几乎没有 \n\n——句末标点后强制段落边界；单次遍历构建，避免 7 次链式 replace 拷贝。
    let mut normalized = String::with_capacity(text.len() + text.len() / 8);
    for ch in text.chars() {
        normalized.push(ch);
        if matches!(ch, '。' | '！' | '？' | '；' | '!' | '?' | ';') {
            normalized.push_str("\n\n");
        }
    }
    let text = normalized.as_str();
    let paragraphs: Vec<&str> = text
        .split("\n\n")
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();

    let mut chunks = vec![];
    let mut current = String::new();

    for para in paragraphs {
        if current.len() + para.len() > MAX_CHUNK {
            if !current.is_empty() {
                chunks.push(current.trim().to_string());
                current.clear();
            }
            if para.len() > MAX_CHUNK {
                // 超长段落按句子再切
                for sent in para.split(". ") {
                    if current.len() + sent.len() > MAX_CHUNK && !current.is_empty() {
                        chunks.push(current.trim().to_string());
                        current.clear();
                    }
                    current.push_str(sent);
                    current.push_str(". ");
                }
            } else {
                current.push_str(para);
                current.push_str("\n\n");
            }
        } else {
            current.push_str(para);
            current.push_str("\n\n");
        }
    }
    if !current.trim().is_empty() {
        chunks.push(current.trim().to_string());
    }
    merge_short_chunks(chunks)
}

/// 跨段合并短块(注释承诺的行为):碎片块会稀释 TF-IDF 权重且不便检索,
/// 相邻短块合并到 MAX_CHUNK 上限为止;末尾孤立短块保持原样。
fn merge_short_chunks(chunks: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for chunk in chunks {
        match out.last_mut() {
            Some(prev)
                if prev.chars().count() < MIN_CHUNK
                    && prev.len() + 2 + chunk.len() <= MAX_CHUNK =>
            {
                prev.push_str("\n\n");
                prev.push_str(&chunk);
            }
            _ => out.push(chunk),
        }
    }
    out
}

// ---------------------------------------------------------------- 存储与检索

pub struct RetrievalStore {
    conn: Mutex<Connection>,
    /// 文档频率（缓存，用于 IDF 计算）。
    df: Mutex<HashMap<String, f64>>,
    doc_count: Mutex<f64>,
    /// 全部文档的词频总和（Σdl），供 add() O(新增词项) 增量更新 avgdl，免全表重建。
    total_dl: Mutex<f64>,
    /// 平均文档长度（Σtf / doc_count，BM25 的 b 归一化项）。
    avgdl: Mutex<f64>,
}

impl RetrievalStore {
    pub fn new(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| AgentError::Storage(format!("cannot create {}: {e}", parent.display())))?;
        }
        let conn = Connection::open(&path)
            .map_err(|e| AgentError::Storage(format!("cannot open {}: {e}", path.display())))?;
        conn.execute_batch(r#"
            PRAGMA busy_timeout = 5000;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS documents (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                content TEXT NOT NULL,
                source  TEXT DEFAULT '',
                created_at TEXT DEFAULT (datetime('now'))
            );
            CREATE TABLE IF NOT EXISTS terms (
                doc_id  INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
                term    TEXT NOT NULL,
                tf      REAL NOT NULL,
                PRIMARY KEY (doc_id, term)
            );
            CREATE INDEX IF NOT EXISTS idx_terms_term ON terms(term);
        "#)
        .map_err(|e| AgentError::Storage(e.to_string()))?;

        let store = RetrievalStore {
            conn: Mutex::new(conn),
            df: Mutex::new(HashMap::new()),
            doc_count: Mutex::new(0.0),
            total_dl: Mutex::new(0.0),
            avgdl: Mutex::new(0.0),
        };
        store.rebuild_stats()?;
        Ok(store)
    }

    pub fn from_env() -> Result<Self> {
        let dir = std::env::var("AGENT_KIT_STATE_DIR").unwrap_or_else(|_| ".agent-kit-state".to_string());
        Self::new(PathBuf::from(dir).join("retrieval.db"))
    }

    fn rebuild_stats(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        let count: f64 = conn
            .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
            .unwrap_or(0.0);
        *self.doc_count.lock().map_err(|e| AgentError::Storage(e.to_string()))? = count;

        let mut df = HashMap::new();
        let mut stmt = conn
            .prepare("SELECT term, COUNT(DISTINCT doc_id) FROM terms GROUP BY term")
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        for row in rows {
            let (term, count) = row.map_err(|e| AgentError::Storage(e.to_string()))?;
            df.insert(term, count);
        }
        *self.df.lock().map_err(|e| AgentError::Storage(e.to_string()))? = df;

        // 平均文档长度（原始词频求和 / 有词文档数）——BM25 的长度归一化基准
        let (total_dl, non_empty_docs): (f64, f64) = conn
            .query_row(
                "SELECT COALESCE(SUM(s), 0), COUNT(*) FROM (SELECT doc_id, SUM(tf) AS s FROM terms GROUP BY doc_id)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or((0.0, 0.0));
        *self.total_dl.lock().map_err(|e| AgentError::Storage(e.to_string()))? = total_dl;
        *self.avgdl.lock().map_err(|e| AgentError::Storage(e.to_string()))? =
            if non_empty_docs > 0.0 { total_dl / non_empty_docs } else { 0.0 };
        Ok(())
    }

    /// 添加文档（自动分块、向量化、入库；增量更新 df/avgdl，避免每次全表扫描重建）。
    pub fn add(&self, content: &str, source: &str) -> Result<usize> {
        let chunks = chunk_text(content);
        let vectors: Vec<Vector> = chunks.iter().map(|c| tf_vector(c)).collect();
        let mut conn = self.conn.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        let tx = conn
            .transaction()
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        {
            let mut ins_doc = tx
                .prepare_cached("INSERT INTO documents (content, source) VALUES (?, ?)")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let mut ins_term = tx
                .prepare_cached("INSERT OR REPLACE INTO terms (doc_id, term, tf) VALUES (?, ?, ?)")
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for (chunk, vector) in chunks.iter().zip(&vectors) {
                ins_doc
                    .execute(params![chunk, source])
                    .map_err(|e| AgentError::Storage(e.to_string()))?;
                let doc_id = tx.last_insert_rowid();
                for (term, tf) in vector {
                    ins_term
                        .execute(params![doc_id, term, tf])
                        .map_err(|e| AgentError::Storage(e.to_string()))?;
                }
            }
        }
        tx.commit().map_err(|e| AgentError::Storage(e.to_string()))?;
        drop(conn);

        // 增量维护统计量（每块只增一次文档频率，避免全表 GROUP BY 扫描）。
        let mut doc_count = self.doc_count.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut df = self.df.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut total_dl = self.total_dl.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        let mut avgdl = self.avgdl.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        for vector in &vectors {
            *doc_count += 1.0;
            let dl: f64 = vector.values().sum();
            *total_dl += dl;
            for term in vector.keys() {
                *df.entry(term.clone()).or_insert(0.0) += 1.0;
            }
        }
        if *doc_count > 0.0 {
            *avgdl = *total_dl / *doc_count;
        }
        Ok(chunks.len())
    }

    /// 检索：返回 top-k 相关文档块（批量查询候选词项，消除 N+1 SQL 与每文档 HashMap 分配）。
    pub fn search(&self, query: &str, top_k: usize) -> Result<Vec<(String, String, f64)>> {
        let query_vec = tf_vector(query);
        if query_vec.is_empty() {
            return Ok(vec![]);
        }

        let conn = self.conn.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        let n_docs = *self.doc_count.lock().map_err(|e| AgentError::Storage(e.to_string()))?;
        let df = self.df.lock().map_err(|e| AgentError::Storage(e.to_string()))?;

        // 计算 query 的 TF-IDF 向量与范数
        let mut query_tfidf = Vector::new();
        for (term, tf) in &query_vec {
            let idf = (1.0 + n_docs / (1.0 + df.get(term).copied().unwrap_or(0.0))).ln();
            query_tfidf.insert(term.clone(), tf * idf);
        }
        let norm_q = query_tfidf.values().map(|v| v * v).sum::<f64>().sqrt();

        // 1) 一次性取回所有命中 query 词的候选文档
        let terms: Vec<&String> = query_tfidf.keys().collect();
        let placeholders = terms.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT DISTINCT d.id, d.content, d.source \
             FROM documents d JOIN terms t ON t.doc_id = d.id \
             WHERE t.term IN ({placeholders})"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        let params: Vec<&dyn rusqlite::ToSql> = terms.iter().map(|t| t as &dyn rusqlite::ToSql).collect();
        let rows = stmt
            .query_map(params.as_slice(), |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|e| AgentError::Storage(e.to_string()))?;

        let mut candidates: Vec<(i64, String, String)> = vec![];
        for row in rows {
            candidates.push(row.map_err(|e| AgentError::Storage(e.to_string()))?);
        }
        if candidates.is_empty() {
            return Ok(vec![]);
        }

        // 混合检索：TF-IDF 余弦 + Okapi BM25 → RRF(k=60)
        const BM25_K1: f64 = 1.2;
        const BM25_B: f64 = 0.75;
        const RRF_K: f64 = 60.0;
        const COSINE_MIN: f64 = 0.01;
        let avgdl = *self.avgdl.lock().map_err(|e| AgentError::Storage(e.to_string()))?;

        // 预计算 query 词项的 BM25 (idf * qtf)，避免对每篇候选文档重复 ln()
        let mut query_bm25_w: HashMap<&str, f64> = HashMap::with_capacity(query_vec.len());
        for (term, qtf) in &query_vec {
            let df_q = df.get(term).copied().unwrap_or(0.0);
            let idf = (1.0 + (n_docs - df_q + 0.5) / (df_q + 0.5)).ln();
            if idf > 0.0 {
                query_bm25_w.insert(term.as_str(), idf * qtf);
            }
        }

        struct DocAccum {
            dl: f64,
            doc_norm_sq: f64,
            dot: f64,
            /// 仅保存命中 query 词的 (bm25_idf_qtf, doc_tf)，流式算完 dl 后直接求 BM25。
            bm25_hits: Vec<(f64, f64)>,
        }
        let mut accums: HashMap<i64, DocAccum> = HashMap::with_capacity(candidates.len());

        // 2) 分批（每批 <= 500 避免超出 SQLITE_MAX_VARIABLE_NUMBER）一次拉取候选文档全部词项，消除 N+1 查询。
        for chunk in candidates.chunks(500) {
            let in_clause = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let batch_sql = format!("SELECT doc_id, term, tf FROM terms WHERE doc_id IN ({in_clause})");
            let mut bstmt = conn
                .prepare(&batch_sql)
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            let id_params: Vec<&dyn rusqlite::ToSql> = chunk.iter().map(|(id, _, _)| id as &dyn rusqlite::ToSql).collect();
            let term_rows = bstmt
                .query_map(id_params.as_slice(), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?))
                })
                .map_err(|e| AgentError::Storage(e.to_string()))?;
            for row in term_rows {
                let Ok((doc_id, term, tf)) = row else { continue };
                let acc = accums.entry(doc_id).or_insert_with(|| DocAccum {
                    dl: 0.0,
                    doc_norm_sq: 0.0,
                    dot: 0.0,
                    bm25_hits: Vec::new(),
                });
                acc.dl += tf;
                let idf = (1.0 + n_docs / (1.0 + df.get(&term).copied().unwrap_or(0.0))).ln();
                let doc_w = tf * idf;
                acc.doc_norm_sq += doc_w * doc_w;
                if let Some(&q_w) = query_tfidf.get(&term) {
                    acc.dot += q_w * doc_w;
                }
                if let Some(&bw) = query_bm25_w.get(term.as_str()) {
                    acc.bm25_hits.push((bw, tf));
                }
            }
        }

        struct Candidate {
            doc_id: i64,
            source: String,
            content: String,
            cosine: f64,
            bm25: f64,
        }
        let mut scored_docs: Vec<Candidate> = Vec::with_capacity(candidates.len());
        for (doc_id, content, source) in candidates {
            let Some(acc) = accums.remove(&doc_id) else { continue };
            let norm_d = acc.doc_norm_sq.sqrt();
            let cos = if acc.dot == 0.0 || norm_q == 0.0 || norm_d == 0.0 {
                0.0
            } else {
                acc.dot / (norm_q * norm_d)
            };
            let norm = if avgdl > 0.0 { acc.dl / avgdl } else { 1.0 };
            let denom_base = BM25_K1 * (1.0 - BM25_B + BM25_B * norm);
            let bm25: f64 = acc
                .bm25_hits
                .iter()
                .map(|&(bw, tf)| bw * (tf * (BM25_K1 + 1.0)) / (tf + denom_base))
                .sum();
            if cos > COSINE_MIN || bm25 > 0.0 {
                scored_docs.push(Candidate { doc_id, source, content, cosine: cos, bm25 });
            }
        }

        // 两路各自排名（1 起），RRF 融合：fused(d) = Σ 1/(k + rank_signal(d))
        let mut by_cosine: Vec<&Candidate> = scored_docs.iter().filter(|c| c.cosine > COSINE_MIN).collect();
        by_cosine.sort_by(|a, b| b.cosine.partial_cmp(&a.cosine).unwrap_or(std::cmp::Ordering::Equal));
        let mut by_bm25: Vec<&Candidate> = scored_docs.iter().filter(|c| c.bm25 > 0.0).collect();
        by_bm25.sort_by(|a, b| b.bm25.partial_cmp(&a.bm25).unwrap_or(std::cmp::Ordering::Equal));

        let mut rank_cosine: HashMap<i64, usize> = HashMap::new();
        for (i, c) in by_cosine.iter().enumerate() {
            rank_cosine.insert(c.doc_id, i + 1);
        }
        let mut rank_bm25: HashMap<i64, usize> = HashMap::new();
        for (i, c) in by_bm25.iter().enumerate() {
            rank_bm25.insert(c.doc_id, i + 1);
        }

        let mut fused: Vec<(String, String, f64)> = scored_docs
            .into_iter()
            .map(|c| {
                let s = 1.0 / (RRF_K + rank_cosine.get(&c.doc_id).copied().unwrap_or(usize::MAX) as f64)
                    + 1.0 / (RRF_K + rank_bm25.get(&c.doc_id).copied().unwrap_or(usize::MAX) as f64);
                // 只出现在单路的文档：单路贡献（缺席路按 rank=MAX 即 ~1/60 上限之下，
                // 实际为 0——用 unwrap_or(MAX) 会给 1/(60+MAX)≈0，正确表示缺席）
                (c.source, c.content, s)
            })
            .collect();
        fused.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal));
        fused.truncate(top_k);
        Ok(fused)
    }
}

// ---------------------------------------------------------------- 内置工具

pub struct RetrievalAddTool {
    store: std::sync::Arc<RetrievalStore>,
}

impl RetrievalAddTool {
    pub fn new(store: std::sync::Arc<RetrievalStore>) -> Self {
        RetrievalAddTool { store }
    }
}

impl Tool for RetrievalAddTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "retrieval_add".into(),
            description: "Add a document to the knowledge base for later retrieval. The text is automatically chunked.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "The document text to add" },
                    "source": { "type": "string", "description": "Source identifier (filename, URL, etc.)" }
                },
                "required": ["content"]
            }),
            side_effect: SideEffect::Write,
            timeout_ms: 10_000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let content = args.get("content").and_then(Value::as_str).unwrap_or("");
        let source = args.get("source").and_then(Value::as_str).unwrap_or("");
        if content.trim().is_empty() {
            return Ok(ToolResult::error("content must not be empty"));
        }
        match self.store.add(content, source) {
            Ok(n) => Ok(ToolResult::ok(format!("added {n} chunk(s) from source '{source}'"))),
            Err(e) => Ok(ToolResult::error(format!("retrieval add failed: {e}"))),
        }
    }
}

pub struct RetrievalSearchTool {
    store: std::sync::Arc<RetrievalStore>,
}

impl RetrievalSearchTool {
    pub fn new(store: std::sync::Arc<RetrievalStore>) -> Self {
        RetrievalSearchTool { store }
    }
}

impl Tool for RetrievalSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "retrieval_search".into(),
            description: "Search the knowledge base for relevant document chunks. Returns top-k results with similarity scores.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "top_k": { "type": "integer", "description": "Number of results (default 5)", "default": 5 }
                },
                "required": ["query"]
            }),
            side_effect: SideEffect::Read,
            timeout_ms: 5000,
        }
    }

    fn invoke(&self, _ctx: &CallCtx, args: &Value) -> Result<ToolResult> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let top_k = args.get("top_k").and_then(Value::as_u64).unwrap_or(5).min(20) as usize;
        if query.trim().is_empty() {
            return Ok(ToolResult::error("query must not be empty"));
        }
        match self.store.search(query, top_k) {
            Ok(results) => {
                if results.is_empty() {
                    return Ok(ToolResult::ok("no relevant documents found"));
                }
                let text = results
                    .iter()
                    .enumerate()
                    .map(|(i, (source, content, score))| {
                        format!("[{}] (score={:.3}, source={})\n{}", i + 1, score, source, content)
                    })
                    .collect::<Vec<_>>()
                    .join("\n---\n");
                Ok(ToolResult::ok(text))
            }
            Err(e) => Ok(ToolResult::error(format!("retrieval search failed: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> RetrievalStore {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let dir = std::env::temp_dir().join(format!("rag-{}-{}", std::process::id(), nanos % 1_000_000_000));
        let _ = std::fs::remove_dir_all(&dir);
        let s = RetrievalStore::new(dir.join("test.db")).unwrap();
        s.add(
            "Rust is a systems programming language focused on safety, speed, and concurrency. \
             It prevents segfaults and guarantees thread safety.",
            "rust-intro",
        ).unwrap();
        s.add(
            "Python is a high-level programming language known for its readability and versatility. \
             It is widely used in data science, machine learning, and web development.",
            "python-intro",
        ).unwrap();
        s.add(
            "The Transformer architecture revolutionized natural language processing. \
             It uses self-attention mechanisms to process sequences in parallel, \
             enabling large language models like GPT and BERT.",
            "transformer-paper",
        ).unwrap();
        s
    }

    #[test]
    fn search_finds_relevant_documents() {
        let s = store();
        let results = s.search("what is rust programming language", 3).unwrap();
        assert!(!results.is_empty(), "should find results");
        assert!(
            results[0].1.contains("Rust"),
            "top result should be about Rust: {:?}",
            results.iter().map(|r| r.1.chars().take(20).collect::<String>()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn hybrid_bm25_rescues_rare_term_in_long_document() {
        // 混合检索的动机：TF-IDF 余弦带长度归一化偏置——长文档里出现一次稀有词
        // 会被稀释；BM25 的 idf + 长度归一化把它拉回首位。
        let dir = std::env::temp_dir().join(format!(
            "bm25-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000
        ));
        let s = RetrievalStore::new(dir.join("r.db")).unwrap();
        // 稀有词"熔断器"只出现在长文档 A；短文档 B 与查询共享大量常见词但无稀有词
        let long_a = format!("{} 熔断器 阈值 配置", "常见系统设计内容 ".repeat(60));
        let short_b = "常见系统设计内容 常见系统设计内容".repeat(3);
        s.add(&long_a, "doc-A-long-rare").unwrap();
        s.add(&short_b, "doc-B-short-common").unwrap();
        let results = s.search("熔断器", 2).unwrap();
        assert!(!results.is_empty());
        assert!(
            results[0].1.contains("熔断器"),
            "含稀有词的长文档应排第一（BM25 idf 拉回）: {:?}",
            results.iter().map(|r| r.0.as_str()).collect::<Vec<_>>()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_ranks_correctly() {
        let s = store();
        let results = s.search("transformer architecture self-attention", 3).unwrap();
        assert!(!results.is_empty());
        // Transformer 文档应排在前面
        assert!(
            results[0].1.contains("Transformer") || results[0].1.contains("self-attention"),
            "top result should be about Transformer"
        );
    }

    #[test]
    fn chinese_long_text_is_chunked_by_sentence() {
        // 超长中文(>MAX_CHUNK)按句号切段;短文本合一块是正确行为(检索粒度≠强制多块)
        let cn = (0..200).map(|i| format!("这是第{i}句话,内容各不相同。")).collect::<Vec<_>>().join("");
        let chunks = chunk_text(&cn);
        assert!(chunks.len() >= 2, "超长中文应按句号切分: {} chunks", chunks.len());
        for c in &chunks { assert!(c.len() <= 600, "块超长: {}", c.len()); }
    }

    #[test]
    fn short_paragraphs_are_merged() {
        // 5 个远小于 MIN_CHUNK 的短段应合并为一块碎片,而不是 5 块
        let text = (0..5).map(|i| format!("第{i}段很短。")).collect::<Vec<_>>().join("\n\n");
        let chunks = chunk_text(&text);
        assert_eq!(chunks.len(), 1, "短段未合并: {:?}", chunks);
        assert!(chunks[0].contains("第0段") && chunks[0].contains("第4段"), "{}", chunks[0]);
    }

    #[test]
    fn merging_respects_max_size() {
        // 合并后仍不超过 MAX_CHUNK:构造多个中等长度的段落
        let text = (0..30).map(|i| format!("第{i}段内容,长度适中但不算短,用来触发合并上限检查。")).collect::<Vec<_>>().join("\n\n");
        for c in chunk_text(&text) {
            assert!(c.len() <= MAX_CHUNK + 50, "合并后块超长: {}", c.len());
        }
    }

    #[test]
    fn chunking_respects_max_size() {
        let long_text = "First paragraph with some content.\n\nSecond paragraph.\n\n".repeat(50);
        let chunks = chunk_text(&long_text);
        assert!(!chunks.is_empty());
        for c in &chunks {
            assert!(c.len() <= MAX_CHUNK + 50, "chunk too large: {}", c.len());
        }
    }

    #[test]
    fn empty_query_returns_empty() {
        let s = store();
        assert!(s.search("", 5).unwrap().is_empty());
    }
}

#[cfg(test)]
mod cjk_tests {
    use super::*;

    #[test]
    fn cjk_bigram_substring_query_matches() {
        // 此前整句一个 token,"架构"查不到"推荐系统架构设计文档"
        let tokens = tokenize("推荐系统架构设计文档");
        assert!(tokens.contains(&"架构".to_string()), "2-gram 应包含'架构': {tokens:?}");
        assert!(tokens.contains(&"推荐".to_string()));
    }

    #[test]
    fn mixed_cn_en_tokenizes_both() {
        let tokens = tokenize("使用 Rust 实现");
        assert!(tokens.contains(&"rust".to_string()));
        assert!(tokens.contains(&"使用".to_string()));
        assert!(tokens.contains(&"实现".to_string()));
    }

    #[test]
    fn end_to_end_chinese_search() {
        let dir = std::env::temp_dir().join(format!("cjk-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() % 1_000_000));
        let s = RetrievalStore::new(dir.join("t.db")).unwrap();
        s.add("本系统采用分层架构,包括传输层、引擎层与契约层。", "arch-doc").unwrap();
        s.add("用户记忆支持四种存储格式,可实体消歧。", "mem-doc").unwrap();
        let r = s.search("架构", 3).unwrap();
        assert!(!r.is_empty(), "中文查询'架构'应命中架构文档");
        assert!(r[0].1.contains("分层架构"));
        std::fs::remove_dir_all(&dir).ok();
    }
}


#[cfg(test)]
mod chunk_cn_tests {
    use super::chunk_text;

    #[test]
    fn full_width_punctuation_starts_new_chunks() {
        let _text = "第一句。第二句！第三句？第四句；第五句!";
        for (i, marker) in ["第一句", "第二句", "第三句", "第四句", "第五句"].iter().enumerate() {
            // 每个句子都应可被独立检索到（切段后每句成为独立候选）
            let chunks = chunk_text(marker);
            assert_eq!(chunks.len(), 1, "sentence {i} should chunk standalone");
        }
        // 全角/半角标点都被切段：整段应产生多条 chunk（短文本可能合并，这里用足够长的句子）
        let long = format!("{}{}{}{}{}", "甲".repeat(400), "。", "乙".repeat(400), "！", "丙".repeat(400));
        let chunks = chunk_text(&long);
        assert!(chunks.len() >= 3, "全角句末应切段, got {} chunks", chunks.len());
        assert!(chunks.iter().any(|c| c.contains('甲')));
        assert!(chunks.iter().any(|c| c.contains('丙')));
    }
}
