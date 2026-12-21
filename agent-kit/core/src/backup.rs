//! 状态目录备份/恢复：一致性 SQLite 快照 + blobs + SHA-256 清单。
//!
//! 这不是增量备份：每次产出完整快照（检查点库 / 检索库 / blobs）。SQLite 用
//! `VACUUM INTO` 生成事务一致的副本（比直接拷 `.db`/WAL 安全），恢复时做
//! `PRAGMA integrity_check` 与逐文件 SHA-256 校验。
//!
//! 边界：只备份 `AGENT_KIT_STATE_DIR`（agent-kit.db / retrieval.db / blobs）。
//! 审计日志若配置在状态目录之外（`AGENT_KIT_AUDIT_LOG`），需由部署层单独备份。

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AgentError, Result};

pub const BACKUP_FORMAT_VERSION: u32 = 1;
const DB_FILES: [&str; 3] = ["agent-kit.db", "retrieval.db", "memory.db"];
const MANIFEST: &str = "backup.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupFile {
    /// 相对备份根目录的路径（`agent-kit.db` / `blobs/b-....txt`）。
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format_version: u32,
    pub created_at_ms: u64,
    pub source: String,
    pub files: Vec<BackupFile>,
}

/// 备份 `state_dir` 到 `out_dir`（目标必须不存在或为空）。返回写出的清单。
pub fn backup(state_dir: &Path, out_dir: &Path) -> Result<BackupManifest> {
    if !state_dir.is_dir() {
        return Err(AgentError::Storage(format!(
            "state dir '{}' does not exist or is not a directory",
            state_dir.display()
        )));
    }
    if out_dir.exists() {
        if !out_dir.is_dir() {
            return Err(AgentError::Storage(format!(
                "backup target '{}' is not a directory",
                out_dir.display()
            )));
        }
        let mut entries = fs::read_dir(out_dir).map_err(io_err)?;
        if entries.next().is_some() {
            return Err(AgentError::Storage(format!(
                "backup target '{}' must be empty (refusing to mix snapshots)",
                out_dir.display()
            )));
        }
    } else {
        fs::create_dir_all(out_dir).map_err(io_err)?;
    }

    // 1) SQLite 一致性快照（VACUUM INTO；WAL 下也安全）。不存在的库跳过。
    for name in DB_FILES {
        let src = state_dir.join(name);
        if !src.is_file() {
            continue;
        }
        vacuum_into(&src, &out_dir.join(name))?;
    }

    // 2) blobs（不跟随符号链接——备份不应把工作区外文件带进来）。
    copy_tree(&state_dir.join("blobs"), &out_dir.join("blobs"))?;

    // 3) 清单：逐文件大小 + SHA-256。
    let mut files = Vec::new();
    collect_files(out_dir, out_dir, &mut files)?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = BackupManifest {
        format_version: BACKUP_FORMAT_VERSION,
        created_at_ms: now_ms(),
        source: state_dir.display().to_string(),
        files,
    };
    fs::write(
        out_dir.join(MANIFEST),
        serde_json::to_vec_pretty(&manifest)?,
    )
    .map_err(io_err)?;
    Ok(manifest)
}

/// 从 `from_dir` 恢复状态到 `state_dir`。目标非空时必须显式 `force`。
/// 返回恢复的文件数；恢复后会校验 SQLite `integrity_check`。
pub fn restore(from_dir: &Path, state_dir: &Path, force: bool) -> Result<usize> {
    let manifest_path = from_dir.join(MANIFEST);
    let raw = fs::read(&manifest_path).map_err(|e| {
        AgentError::Storage(format!("cannot read {}: {e}", manifest_path.display()))
    })?;
    let manifest: BackupManifest = serde_json::from_slice(&raw)
        .map_err(|e| AgentError::Storage(format!("invalid backup manifest: {e}")))?;
    if manifest.format_version > BACKUP_FORMAT_VERSION {
        return Err(AgentError::Storage(format!(
            "backup format {} is newer than supported {}",
            manifest.format_version, BACKUP_FORMAT_VERSION
        )));
    }
    if state_dir.exists() {
        if !state_dir.is_dir() {
            return Err(AgentError::Storage(format!(
                "restore target '{}' is not a directory",
                state_dir.display()
            )));
        }
        let mut entries = fs::read_dir(state_dir).map_err(io_err)?;
        if entries.next().is_some() && !force {
            return Err(AgentError::Storage(format!(
                "restore target '{}' is not empty; stop the base and pass --force (existing files may be overwritten)",
                state_dir.display()
            )));
        }
    } else {
        fs::create_dir_all(state_dir).map_err(io_err)?;
    }

    // 先整体校验（大小 + 流式 SHA-256），再落盘——避免半套恢复与大库整读 OOM。
    for f in &manifest.files {
        let rel = safe_rel(&f.path)?;
        let src = from_dir.join(rel);
        let (bytes_len, digest) = sha256_file(&src).map_err(|e| {
            AgentError::Storage(format!("cannot read backup file {}: {e}", src.display()))
        })?;
        if bytes_len != f.bytes {
            return Err(AgentError::Storage(format!(
                "backup file '{}' size mismatch",
                f.path
            )));
        }
        if digest != f.sha256 {
            return Err(AgentError::Storage(format!(
                "backup file '{}' checksum mismatch",
                f.path
            )));
        }
    }
    // 覆盖 SQLite 库前先清理残留的 -wal/-shm，防止 SQLite 重开时把旧 WAL 回放到新恢复的库导致损坏。
    for name in DB_FILES {
        if manifest.files.iter().any(|f| f.path == name) {
            for suffix in ["-wal", "-shm"] {
                let sidecar = state_dir.join(format!("{name}{suffix}"));
                if sidecar.exists() {
                    let _ = fs::remove_file(&sidecar);
                }
            }
        }
    }
    for f in &manifest.files {
        let rel = safe_rel(&f.path)?;
        let dst = state_dir.join(&rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(io_err)?;
        }
        fs::copy(from_dir.join(&rel), &dst).map_err(io_err)?;
    }

    // 恢复后校验数据库可读且完整。
    for name in DB_FILES {
        let db = state_dir.join(name);
        if db.is_file() {
            let conn = rusqlite::Connection::open(&db).map_err(io_err)?;
            let verdict: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .map_err(io_err)?;
            if verdict != "ok" {
                return Err(AgentError::Storage(format!(
                    "restored database '{}' failed integrity_check: {verdict}",
                    db.display()
                )));
            }
        }
    }
    Ok(manifest.files.len())
}

fn vacuum_into(src: &Path, dst: &Path) -> Result<()> {
    let conn = rusqlite::Connection::open(src).map_err(io_err)?;
    // SQLite 的 VACUUM INTO 接受字符串字面量；路径里的单引号按 SQL 规则转义。
    let dst_literal = dst.to_string_lossy().replace('\'', "''");
    conn.execute_batch(&format!("VACUUM INTO '{dst_literal}'"))
        .map_err(|e| AgentError::Storage(format!("cannot snapshot {}: {e}", src.display())))?;
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    if !src.exists() {
        return Ok(());
    }
    if !src.is_dir() {
        return Err(AgentError::Storage(format!(
            "'{}' is not a directory",
            src.display()
        )));
    }
    fs::create_dir_all(dst).map_err(io_err)?;
    for entry in fs::read_dir(src).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        let ft = entry.file_type().map_err(io_err)?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ft.is_symlink() {
            // 备份不跟随链接：既不外带工作区外文件，也避免环。
            continue;
        }
        if ft.is_dir() {
            copy_tree(&from, &to)?;
        } else if ft.is_file() {
            fs::copy(&from, &to).map_err(io_err)?;
        }
    }
    Ok(())
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<BackupFile>) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        let ft = entry.file_type().map_err(io_err)?;
        let path = entry.path();
        if ft.is_symlink() || ft.is_dir() {
            if ft.is_dir() {
                collect_files(root, &path, out)?;
            }
            continue;
        }
        if !ft.is_file() || path.file_name().map(|n| n == MANIFEST).unwrap_or(false) {
            continue;
        }
        let (bytes_len, sha256) = sha256_file(&path)?;
        let rel = path
            .strip_prefix(root)
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        out.push(BackupFile {
            path: rel.to_string_lossy().replace('\\', "/"),
            bytes: bytes_len,
            sha256,
        });
    }
    Ok(())
}

fn safe_rel(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if p.is_absolute() {
        return Err(AgentError::Storage(format!(
            "backup path '{path}' must be relative"
        )));
    }
    for c in p.components() {
        if matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(AgentError::Storage(format!(
                "backup path '{path}' escapes the backup root"
            )));
        }
    }
    Ok(p.to_path_buf())
}

fn sha256_file(path: &Path) -> Result<(u64, String)> {
    use std::fmt::Write as _;
    use std::io::Read as _;
    let mut file = fs::File::open(path).map_err(io_err)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(io_err)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
        total += n as u64;
    }
    let digest = ctx.finish();
    let mut out = String::with_capacity(digest.as_ref().len() * 2);
    for b in digest.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    Ok((total, out))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn io_err(e: impl std::fmt::Display) -> AgentError {
    AgentError::Storage(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{Cursor, Message, RunState, RunStatus, StateStore as _};

    fn state(run_id: &str) -> RunState {
        RunState {
            run_id: run_id.to_string(),
            parent_run_id: None,
            session_id: "s-1".to_string(),
            profile: "default".to_string(),
            depth: 0,
            input: "go".to_string(),
            messages: vec![Message::user("hello")],
            notes: vec![],
            steps: 1,
            cursor: Cursor::AwaitModel,
            status: RunStatus::Running,
            pending_calls: vec![],
            answer: None,
            suspended: None,
            approved_call: None,
            roles: vec![],
            todos: vec![],
            revisions: 0,
            output_retries: 0,
            used_tokens: 0,
            used_cost_micros: 0,
            started_at_ms: 0,
            continue_session: false,
            state_version: crate::contracts::RUN_STATE_VERSION,
            failure: None,
        }
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "backup-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                % 1_000_000
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trip_restores_checkpoint_retrieval_and_blobs() {
        let src = temp("src");
        let dst = temp("dst");
        let out = temp("out");
        fs::remove_dir_all(&dst).unwrap(); // 恢复到不存在目录
        fs::remove_dir_all(&out).unwrap();
        let db = crate::defaults::SqliteStateStore::new(src.join("agent-kit.db")).unwrap();
        db.save_run(&state("r-1")).unwrap();
        let retrieval =
            crate::engine::retrieval::RetrievalStore::new(src.join("retrieval.db")).unwrap();
        retrieval
            .add("Rust ownership and borrowing", "rust-doc")
            .unwrap();
        fs::create_dir_all(src.join("blobs")).unwrap();
        fs::write(src.join("blobs/b-0123456789abcdef.txt"), "spilled payload").unwrap();

        let manifest = backup(&src, &out).unwrap();
        assert!(manifest.files.iter().any(|f| f.path == "agent-kit.db"));
        assert!(manifest.files.iter().any(|f| f.path == "retrieval.db"));
        assert!(manifest
            .files
            .iter()
            .any(|f| f.path == "blobs/b-0123456789abcdef.txt"));
        assert!(out.join("backup.json").is_file());

        let n = restore(&out, &dst, false).unwrap();
        assert_eq!(n, manifest.files.len());
        let restored = crate::defaults::SqliteStateStore::new(dst.join("agent-kit.db")).unwrap();
        assert_eq!(restored.load_run("r-1").unwrap().unwrap().steps, 1);
        assert_eq!(
            fs::read_to_string(dst.join("blobs/b-0123456789abcdef.txt")).unwrap(),
            "spilled payload"
        );
        let retrieval2 =
            crate::engine::retrieval::RetrievalStore::new(dst.join("retrieval.db")).unwrap();
        assert!(!retrieval2.search("ownership", 3).unwrap().is_empty());

        // 目标非空且未 --force：拒绝（防误覆盖）
        fs::write(dst.join("keep.txt"), "x").unwrap();
        assert!(restore(&out, &dst, false).is_err());
        // --force 只覆盖快照内文件，不清空其他文件
        assert!(restore(&out, &dst, true).is_ok());
        assert!(dst.join("keep.txt").exists());

        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&dst).ok();
        fs::remove_dir_all(&out).ok();
    }

    #[test]
    fn restore_rejects_tampered_file() {
        let src = temp("src2");
        let out = temp("out2");
        fs::remove_dir_all(&out).unwrap();
        fs::create_dir_all(src.join("blobs")).unwrap();
        fs::write(src.join("blobs/b-0123456789abcdef.txt"), "original").unwrap();
        backup(&src, &out).unwrap();
        fs::write(out.join("blobs/b-0123456789abcdef.txt"), "tampered").unwrap();
        let dst = temp("dst2");
        let err = restore(&out, &dst, true).unwrap_err().to_string();
        assert!(err.contains("checksum mismatch"), "{err}");
        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&dst).ok();
        fs::remove_dir_all(&out).ok();
    }

    #[test]
    fn backup_includes_memory_db_and_restore_cleans_stale_wal() {
        let src = temp("src3");
        let dst = temp("dst3");
        let out = temp("out3");
        fs::remove_dir_all(&out).unwrap();

        let db = crate::defaults::SqliteStateStore::new(src.join("agent-kit.db")).unwrap();
        db.save_run(&state("r-clean")).unwrap();
        let mem = crate::engine::memory::HybridMemoryStore::new(src.join("memory.db")).unwrap();
        mem.store(&crate::engine::memory::MemoryRecord::simple("k", "v")).unwrap();

        let manifest = backup(&src, &out).unwrap();
        assert!(manifest.files.iter().any(|f| f.path == "memory.db"), "memory.db 应纳入备份");

        // 在目标目录放置过期 WAL/SHM 残骸，确认 restore --force 覆盖前将其清理
        fs::write(dst.join("agent-kit.db-wal"), b"stale wal junk").unwrap();
        fs::write(dst.join("agent-kit.db-shm"), b"stale shm junk").unwrap();
        restore(&out, &dst, true).unwrap();
        assert!(!dst.join("agent-kit.db-wal").exists(), "恢复后不应残留旧 WAL");
        assert!(!dst.join("agent-kit.db-shm").exists(), "恢复后不应残留旧 SHM");
        let restored_mem = crate::engine::memory::HybridMemoryStore::new(dst.join("memory.db")).unwrap();
        assert!(restored_mem.get_simple("k").unwrap().is_some());

        fs::remove_dir_all(&src).ok();
        fs::remove_dir_all(&dst).ok();
        fs::remove_dir_all(&out).ok();
    }
}
