use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::Value;

use crate::contracts::{Message, RunState, SessionSnapshot, StateStore};
use crate::error::{AgentError, Result};

/// 进程内，只保留每个运行的最新检查点。重启即丢失。
/// 保存时克隆一次（状态机仍持有可变状态）；持久化路径的写放大见 `FileStateStore` 的增量追加。
#[derive(Default)]
pub struct InMemoryStateStore {
    runs: Mutex<BTreeMap<String, RunState>>,
    scratch: Mutex<BTreeMap<String, BTreeMap<String, Value>>>,
    sessions: Mutex<BTreeMap<String, SessionSnapshot>>,
}

impl InMemoryStateStore {
    pub fn new() -> Self {
        Self::default()
    }
}

fn poisoned() -> AgentError {
    AgentError::Storage("store poisoned".to_string())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl StateStore for InMemoryStateStore {
    fn supports_sessions(&self) -> bool { true }

    fn save_run(&self, state: &RunState) -> Result<()> {
        self.runs.lock().map_err(|_| poisoned())?.insert(state.run_id.clone(), state.clone());
        Ok(())
    }

    fn load_run(&self, run_id: &str) -> Result<Option<RunState>> {
        Ok(self.runs.lock().map_err(|_| poisoned())?.get(run_id).cloned())
    }

    fn save_scratch(&self, session_id: &str, scratch: &BTreeMap<String, Value>) -> Result<()> {
        self.scratch.lock().map_err(|_| poisoned())?.insert(session_id.to_string(), scratch.clone());
        Ok(())
    }

    fn load_scratch(&self, session_id: &str) -> Result<BTreeMap<String, Value>> {
        Ok(self.scratch.lock().map_err(|_| poisoned())?.get(session_id).cloned().unwrap_or_default())
    }

    fn load_session(&self, session_id: &str) -> Result<Option<SessionSnapshot>> {
        Ok(self.sessions.lock().map_err(|_| poisoned())?.get(session_id).cloned())
    }

    fn save_session(&self, session: &SessionSnapshot) -> Result<()> {
        let mut sessions = self.sessions.lock().map_err(|_| poisoned())?;
        let version = sessions.get(&session.session_id).map(|s| s.version).unwrap_or(0) + 1;
        let mut snap = session.clone();
        snap.version = version;
        snap.updated_at_ms = now_ms();
        sessions.insert(session.session_id.clone(), snap);
        Ok(())
    }
}

/// 文件后端（内置名 `file`）：**增量追加**——消息按内容寻址只写一次（`messages.jsonl`），
/// 每次迁移只追加一条轻量状态行（`runs.jsonl`，含消息引用与游标）。
/// 这样每步的写入量是 O(新增消息) 而不是 O(全部历史)，长会话不再平方级写放大。
/// 草稿区每个会话一个 `<dir>/scratch/<session>.json`；基座重启后重放日志即可恢复。
///
/// 目录来自 `AGENT_KIT_STATE_DIR`，缺省 `./.agent-kit-state`。
pub struct FileStateStore {
    dir: PathBuf,
    /// 串行化 runs.jsonl / messages.jsonl 追加与偏移记录，避免并发 save_run 偏移错位。
    write_lock: Mutex<()>,
    /// 每个 run 已写入的消息数（增量游标）。重启后由 load 阶段重建，这里只在进程内加速。
    saved_messages: Mutex<BTreeMap<String, usize>>,
    /// 偏移索引（热路径）：run -> 最新状态行偏移；run -> 各消息行偏移。
    /// 命中时 load 用 seek 直读，不再全扫；冷启动第一次 load 全扫建立。
    state_offsets: Mutex<BTreeMap<String, u64>>,
    message_offsets: Mutex<BTreeMap<String, Vec<u64>>>,
    /// 上一次 load 扫描的行数（观测/测试用；热路径应远小于全文件）。
    last_scan_lines: std::sync::atomic::AtomicUsize,
}

impl FileStateStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        FileStateStore {
            dir: dir.into(),
            write_lock: Mutex::new(()),
            saved_messages: Mutex::new(BTreeMap::new()),
            state_offsets: Mutex::new(BTreeMap::new()),
            message_offsets: Mutex::new(BTreeMap::new()),
            last_scan_lines: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// 上一次 load_run 实际扫描的行数：热路径（索引命中）应只扫该 run 自己的行。
    pub fn last_scan_lines(&self) -> usize {
        self.last_scan_lines.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn file_len(path: &PathBuf) -> u64 {
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }

    /// 从 offset 起读出剩余各行（不含越界），返回 (行文本, 行起始偏移)。
    fn lines_from(path: &PathBuf, offset: u64) -> Vec<(String, u64)> {
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        let Ok(file) = std::fs::File::open(path) else { return vec![] };
        let mut reader = BufReader::new(file);
        if reader.seek(SeekFrom::Start(offset)).is_err() {
            return vec![];
        }
        let mut out = vec![];
        let mut pos = offset;
        let mut buf = String::new();
        loop {
            buf.clear();
            let start = pos;
            match reader.read_line(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    pos += n as u64;
                    out.push((buf.trim_end_matches(['\r', '\n']).to_string(), start));
                }
                Err(_) => break,
            }
        }
        out
    }

    /// 从单个打开的 BufReader 按指定偏移列表逐行 seek 直读（O(M) 而非每条读到 EOF 的 O(M·L)）。
    fn read_lines_at(path: &PathBuf, offsets: &[u64]) -> Vec<String> {
        use std::io::{BufRead, BufReader, Seek, SeekFrom};
        let Ok(file) = std::fs::File::open(path) else { return vec![] };
        let mut reader = BufReader::new(file);
        let mut out = Vec::with_capacity(offsets.len());
        let mut buf = String::new();
        for &off in offsets {
            if reader.seek(SeekFrom::Start(off)).is_err() {
                continue;
            }
            buf.clear();
            match reader.read_line(&mut buf) {
                Ok(0) | Err(_) => continue,
                Ok(_) => out.push(buf.trim_end_matches(['\r', '\n']).to_string()),
            }
        }
        out
    }

    /// 从 `AGENT_KIT_STATE_DIR` 读目录，缺省 `./.agent-kit-state`。
    pub fn from_env() -> Self {
        let dir = std::env::var("AGENT_KIT_STATE_DIR").unwrap_or_else(|_| ".agent-kit-state".to_string());
        Self::new(dir)
    }

    fn runs_path(&self) -> PathBuf {
        self.dir.join("runs.jsonl")
    }

    fn messages_path(&self) -> PathBuf {
        self.dir.join("messages.jsonl")
    }

    fn scratch_path(&self, session_id: &str) -> PathBuf {
        let safe: String = session_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        self.dir.join("scratch").join(format!("{safe}.json"))
    }

    fn session_path(&self, session_id: &str) -> PathBuf {
        let safe: String = session_id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .collect();
        self.dir.join("sessions").join(format!("{safe}.json"))
    }
}

/// 状态行的零消息克隆序列化视图（避免 `..state.clone()` 先深拷贝全部 messages 再丢弃）。
#[derive(serde::Serialize)]
struct StateLineRef<'a> {
    run_id: &'a str,
    message_refs: Vec<String>,
    parent_run_id: &'a Option<String>,
    session_id: &'a str,
    profile: &'a str,
    depth: u32,
    input: &'a str,
    messages: &'static [Message],
    notes: &'a [String],
    steps: u32,
    cursor: &'a crate::contracts::Cursor,
    status: crate::contracts::RunStatus,
    pending_calls: &'a [crate::contracts::ToolCall],
    answer: &'a Option<String>,
    suspended: &'a Option<crate::contracts::Suspension>,
    approved_call: &'a Option<String>,
    roles: &'a [String],
    todos: &'a [crate::contracts::TodoItem],
    revisions: u32,
    output_retries: u32,
    used_tokens: u64,
    used_cost_micros: u64,
    started_at_ms: u64,
    continue_session: bool,
    state_version: u32,
    failure: &'a Option<String>,
}

fn message_id(run_id: &str, index: usize) -> String {
    format!("{run_id}#{index}")
}

impl StateStore for FileStateStore {
    fn supports_sessions(&self) -> bool { true }

    fn save_run(&self, state: &RunState) -> Result<()> {
        use std::io::{Seek, SeekFrom};
        fs::create_dir_all(&self.dir).map_err(|e| AgentError::Storage(format!("cannot create {}: {e}", self.dir.display())))?;

        // 状态行序列化放到写锁之外（零消息深拷贝）。
        let refs: Vec<String> = (0..state.messages.len()).map(|i| message_id(&state.run_id, i)).collect();
        let state_line = serde_json::to_string(&StateLineRef {
            run_id: &state.run_id,
            message_refs: refs,
            parent_run_id: &state.parent_run_id,
            session_id: &state.session_id,
            profile: &state.profile,
            depth: state.depth,
            input: &state.input,
            messages: &[],
            notes: &state.notes,
            steps: state.steps,
            cursor: &state.cursor,
            status: state.status,
            pending_calls: &state.pending_calls,
            answer: &state.answer,
            suspended: &state.suspended,
            approved_call: &state.approved_call,
            roles: &state.roles,
            todos: &state.todos,
            revisions: state.revisions,
            output_retries: state.output_retries,
            used_tokens: state.used_tokens,
            used_cost_micros: state.used_cost_micros,
            started_at_ms: state.started_at_ms,
            continue_session: state.continue_session,
            state_version: state.state_version,
            failure: &state.failure,
        })?;

        let _wguard = self.write_lock.lock().map_err(|_| poisoned())?;

        // 1) 只追加新增的消息（每条只写一次；同 run 同下标不重写），并记录精确行偏移进索引。
        let mut cursor = self.saved_messages.lock().map_err(|_| poisoned())?;
        let already = *cursor.get(&state.run_id).unwrap_or(&0);
        if state.messages.len() > already {
            let mut offsets = self.message_offsets.lock().map_err(|_| poisoned())?;
            let entry = offsets.entry(state.run_id.clone()).or_default();
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.messages_path())
                .map_err(|e| AgentError::Storage(format!("cannot open {}: {e}", self.messages_path().display())))?;
            let mut off = file.seek(SeekFrom::End(0)).unwrap_or_else(|_| Self::file_len(&self.messages_path()));
            let mut batch = String::new();
            for (i, msg) in state.messages[already..].iter().enumerate() {
                let line = serde_json::to_string(&(i + already, &state.run_id, msg))?;
                entry.push(off);
                off += line.len() as u64 + 1;
                batch.push_str(&line);
                batch.push('\n');
            }
            file.write_all(batch.as_bytes())?;
            cursor.insert(state.run_id.clone(), state.messages.len());
        }
        drop(cursor);

        // 2) 追加一条轻量状态行（引用消息而非内联）。
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.runs_path())
            .map_err(|e| AgentError::Storage(format!("cannot open {}: {e}", self.runs_path().display())))?;
        let state_off = file.seek(SeekFrom::End(0)).unwrap_or_else(|_| Self::file_len(&self.runs_path()));
        writeln!(file, "{state_line}")?;
        self.state_offsets.lock().map_err(|_| poisoned())?.insert(state.run_id.clone(), state_off);
        Ok(())
    }

    fn load_run(&self, run_id: &str) -> Result<Option<RunState>> {
        let scanned = &self.last_scan_lines;
        let scan = |n: usize| scanned.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
        scanned.store(0, std::sync::atomic::Ordering::SeqCst);

        // 热路径：状态行偏移命中时 seek 直读该 run 的状态行（其后可能缀有别的 run）。
        let indexed_state = self.state_offsets.lock().map_err(|_| poisoned())?.get(run_id).copied();
        let last = match indexed_state {
            Some(off) => {
                let lines = Self::lines_from(&self.runs_path(), off);
                scan(lines.len());
                lines
                    .into_iter()
                    .filter_map(|(l, _)| serde_json::from_str::<serde_json::Value>(&l).ok())
                    .rfind(|v| v.get("run_id").and_then(Value::as_str) == Some(run_id))
            }
            None => {
                // 冷路径：用 BufReader 单次遍历状态日志并精确记录字节偏移，每行只解析 1 次 JSON。
                let lines = Self::lines_from(&self.runs_path(), 0);
                if lines.is_empty() && !self.runs_path().exists() {
                    return Ok(None);
                }
                let count = lines.len();
                let mut offsets = self.state_offsets.lock().map_err(|_| poisoned())?;
                offsets.clear();
                let mut last = None;
                for (l, off) in lines {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) else { continue };
                    if let Some(id) = v.get("run_id").and_then(Value::as_str) {
                        offsets.insert(id.to_string(), off);
                        if id == run_id {
                            last = Some(v);
                        }
                    }
                }
                scan(count);
                last
            }
        };
        let Some(last) = last else { return Ok(None) };

        // 消息：索引命中则单文件句柄逐偏移读单行（O(M)）；否则全扫消息日志重建索引与增量游标。
        let indexed_msgs = self.message_offsets.lock().map_err(|_| poisoned())?.get(run_id).cloned();
        let mut messages: BTreeMap<usize, Message> = BTreeMap::new();
        match indexed_msgs {
            Some(offsets) => {
                let lines = Self::read_lines_at(&self.messages_path(), &offsets);
                scan(lines.len());
                for l in lines {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) {
                        let idx = v.get(0).and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Ok(msg) = serde_json::from_value::<Message>(v.get(2).cloned().unwrap_or(Value::Null)) {
                            messages.insert(idx, msg);
                        }
                    }
                }
            }
            None => {
                let mut saved_upto = 0usize;
                let lines = Self::lines_from(&self.messages_path(), 0);
                if !lines.is_empty() {
                    let count = lines.len();
                    let mut index = self.message_offsets.lock().map_err(|_| poisoned())?;
                    let entry = index.entry(run_id.to_string()).or_default();
                    entry.clear();
                    for (l, off) in lines {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) else { continue };
                        if v.get(1).and_then(Value::as_str) != Some(run_id) {
                            continue;
                        }
                        entry.push(off);
                        let idx = v.get(0).and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Ok(msg) = serde_json::from_value::<Message>(v.get(2).cloned().unwrap_or(Value::Null)) {
                            messages.insert(idx, msg);
                            saved_upto = saved_upto.max(idx + 1);
                        }
                    }
                    scan(count);
                }
                self.saved_messages
                    .lock()
                    .map_err(|_| poisoned())?
                    .insert(run_id.to_string(), saved_upto);
            }
        }

        let count = last.get("message_refs").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0);
        let ordered: Vec<Message> = (0..count).filter_map(|i| messages.remove(&i)).collect();
        let mut state: RunState = serde_json::from_value(last).map_err(AgentError::from)?;
        state.messages = ordered;
        Ok(Some(state))
    }

    fn save_scratch(&self, session_id: &str, scratch: &BTreeMap<String, Value>) -> Result<()> {
        let path = self.scratch_path(session_id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| AgentError::Storage(format!("cannot create {}: {e}", parent.display())))?;
        }
        let text = serde_json::to_string(scratch)?;
        fs::write(&path, text).map_err(|e| AgentError::Storage(format!("cannot write {}: {e}", path.display())))?;
        Ok(())
    }

    fn load_scratch(&self, session_id: &str) -> Result<BTreeMap<String, Value>> {
        let Ok(text) = fs::read_to_string(self.scratch_path(session_id)) else {
            return Ok(BTreeMap::new());
        };
        Ok(serde_json::from_str(&text)?)
    }

    fn load_session(&self, session_id: &str) -> Result<Option<SessionSnapshot>> {
        let path = self.session_path(session_id);
        let Ok(text) = fs::read_to_string(&path) else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&text)?))
    }

    fn save_session(&self, session: &SessionSnapshot) -> Result<()> {
        let path = self.session_path(&session.session_id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| AgentError::Storage(format!("cannot create {}: {e}", parent.display())))?;
        }
        let previous = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<SessionSnapshot>(&t).ok());
        let mut snap = session.clone();
        snap.version = previous.map(|p| p.version).unwrap_or(0) + 1;
        snap.updated_at_ms = now_ms();
        let text = serde_json::to_string(&snap)?;
        // 唯一临时文件 + rename：并发保存同一会话不会撞上同一个 .tmp 文件，并发读不会读到半截 JSON。
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = path.with_extension(format!(
            "json.tmp-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::write(&tmp, text).map_err(|e| AgentError::Storage(format!("cannot write {}: {e}", tmp.display())))?;
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(AgentError::Storage(format!("cannot rename {}: {e}", path.display())));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{Cursor, RunStatus};
    use serde_json::json;

    fn state(run_id: &str, steps: u32) -> RunState {
        RunState {
            run_id: run_id.to_string(),
            parent_run_id: None,
            session_id: "s-1".to_string(),
            profile: "default".to_string(),
            depth: 0,
            input: "go".to_string(),
            messages: vec![],
            notes: vec![],
            steps,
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

    #[test]
    fn in_memory_roundtrip() {
        let s = InMemoryStateStore::new();
        s.save_run(&state("r-1", 1)).unwrap();
        assert_eq!(s.load_run("r-1").unwrap().unwrap().steps, 1);
        assert!(s.load_run("r-2").unwrap().is_none());
    }

    #[test]
    fn session_snapshot_roundtrips_with_version_increments() {
        let snap = |msgs: Vec<Message>| SessionSnapshot {
            session_id: "s-1".into(),
            messages: msgs,
            version: 0,
            updated_at_ms: 0,
        };
        let s = InMemoryStateStore::new();
        s.save_session(&snap(vec![Message::user("one")])).unwrap();
        let first = s.load_session("s-1").unwrap().unwrap();
        assert_eq!(first.version, 1);
        assert_eq!(first.messages[0].content, "one");

        s.save_session(&snap(vec![Message::user("one"), Message::assistant("two")])).unwrap();
        let second = s.load_session("s-1").unwrap().unwrap();
        assert_eq!(second.version, 2);
        assert_eq!(second.messages.len(), 2);
        assert!(second.updated_at_ms > 0);

        // 文件后端重启后仍可读。
        let dir = std::env::temp_dir().join(format!("agent-kit-test-session-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = FileStateStore::new(&dir);
        file.save_session(&snap(vec![Message::user("persisted")])).unwrap();
        let reopened = FileStateStore::new(&dir);
        let loaded = reopened.load_session("s-1").unwrap().unwrap();
        assert_eq!(loaded.messages[0].content, "persisted");
        assert_eq!(loaded.version, 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_store_roundtrip_and_reload_after_restart() {
        let dir = std::env::temp_dir().join(format!("agent-kit-test-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let first = FileStateStore::new(&dir);
        let mut s1 = state("r-1", 1);
        s1.messages = vec![Message::user("go")];
        first.save_run(&s1).unwrap();
        // 同一 run 的第二个检查点：历史变长了。
        let mut s2 = state("r-1", 2);
        s2.messages = vec![Message::user("go"), Message::assistant("hi")];
        first.save_run(&s2).unwrap();
        first.save_run(&state("r-2", 9)).unwrap();
        let mut scratch = BTreeMap::new();
        scratch.insert("planner".to_string(), json!({"step": 3}));
        first.save_scratch("s-1", &scratch).unwrap();

        // 增量性：消息只写一次（r-1 共 2 条消息 = 2 行），状态行每次迁移一条（3 行）。
        let msg_lines = fs::read_to_string(dir.join("messages.jsonl")).unwrap().lines().count();
        assert_eq!(msg_lines, 2, "消息按 (run, 下标) 只写一次");
        let state_lines = fs::read_to_string(dir.join("runs.jsonl")).unwrap().lines().count();
        assert_eq!(state_lines, 3, "每次迁移一条轻量状态行");

        // 模拟重启：新实例从磁盘加载并重放。
        let second = FileStateStore::new(&dir);
        let loaded = second.load_run("r-1").unwrap().unwrap();
        assert_eq!(loaded.steps, 2, "同一 run 取最后一条状态");
        assert_eq!(loaded.messages.len(), 2, "消息按引用重放回来");
        assert_eq!(loaded.messages[0].content, "go");
        assert_eq!(loaded.messages[1].content, "hi");
        assert_eq!(second.load_run("r-2").unwrap().unwrap().steps, 9);
        assert!(second.load_run("r-missing").unwrap().is_none());
        assert_eq!(second.load_scratch("s-1").unwrap().get("planner").cloned(), Some(json!({"step": 3})));
        assert!(second.load_scratch("s-other").unwrap().is_empty());

        // 重启后继续保存：增量游标已重建，不重写旧消息。
        let mut s3 = loaded.clone();
        s3.steps = 3;
        s3.messages.push(Message::user("again"));
        second.save_run(&s3).unwrap();
        let msg_lines = fs::read_to_string(dir.join("messages.jsonl")).unwrap().lines().count();
        assert_eq!(msg_lines, 3, "重启后只追加新消息，不重写旧的");
        let third = FileStateStore::new(&dir);
        assert_eq!(third.load_run("r-1").unwrap().unwrap().messages.len(), 3);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn warm_load_uses_the_offset_index_instead_of_a_full_scan() {
        let dir = std::env::temp_dir().join(format!("agent-kit-test-idx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = FileStateStore::new(&dir);
        // 三个 run 各保存若干步，制造可观的日志量。
        for r in 0..3 {
            for step in 1..=6 {
                let mut st = state(&format!("r-{r}"), step);
                st.messages = (0..step).map(|i| Message::user(format!("m{i}"))).collect();
                store.save_run(&st).unwrap();
            }
        }
        let total_lines = fs::read_to_string(dir.join("messages.jsonl")).unwrap().lines().count()
            + fs::read_to_string(dir.join("runs.jsonl")).unwrap().lines().count();

        // 冷启动（新实例）：全扫一次并建立索引。
        let cold = FileStateStore::new(&dir);
        let loaded = cold.load_run("r-1").unwrap().unwrap();
        assert_eq!(loaded.messages.len(), 6);
        let cold_scan = cold.last_scan_lines();
        assert!(cold_scan >= total_lines, "冷启动应全扫：{cold_scan} < {total_lines}");

        // 热路径（同实例再 load）：只读该 run 自己的行。
        cold.load_run("r-1").unwrap().unwrap();
        let warm_scan = cold.last_scan_lines();
        assert!(
            warm_scan <= 14 && warm_scan < cold_scan / 2,
            "热路径应命中偏移索引只扫本 run 的行：warm={warm_scan} cold={cold_scan}"
        );
        // 索引路径的内容与冷路径一致。
        assert_eq!(cold.load_run("r-2").unwrap().unwrap().messages.len(), 6);

        fs::remove_dir_all(&dir).unwrap();
    }
}
