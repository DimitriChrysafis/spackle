use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::PRODUCT_NAME;
use crate::event::{AgentEvent, EventKind};
use crate::message::{ContentBlock, Message, Transcript};

/// Journal record kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRecordKind {
    Turn,
    /// A message (user, assistant, or tool result).
    Message,
    /// A tool call (assistant-initiated).
    ToolCall,
    /// A tool result.
    ToolResult,
    /// A loop-guard decision (blocked or not).
    LoopDecision,
    /// A checkpoint marker (transcript snapshot taken).
    Checkpoint,
    /// Session metadata updates (title, model, profile).
    Meta,
}

/// One stored record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    /// Monotonic-ish sequence number within the journal.
    pub seq: u64,
    pub timestamp: SystemTime,
    pub kind: SessionRecordKind,
    pub session_id: SessionId,
    /// Message role, when relevant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Textual content, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Tool name, when relevant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Tool call id, when relevant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// Tool arguments (JSON), when relevant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<JsonValue>,
    /// Tool result (JSON), when relevant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<JsonValue>,
    /// Model that produced the record, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Extra context (bounded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<JsonValue>,
}

/// A stable session identifier derived from the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    /// Derive from a canonical workspace path.
    pub fn from_workspace(canonical_workspace: &Path) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(canonical_workspace.as_os_str().as_encoded_bytes());
        let digest = hasher.finalize();
        let hex: String = digest
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(format!("ws-{hex}"))
    }

    /// The raw identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Journal file name for this session.
    #[must_use]
    pub fn journal_file_name(&self) -> String {
        format!("{}.jsonl", self.0)
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::str::FromStr for SessionId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.starts_with("ws-") && s.len() == 19 && s[3..].bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self(s.to_owned()))
        } else {
            Err(format!(
                "not a valid session id: `{s}` (expected ws-<16 hex>)"
            ))
        }
    }
}

/// Errors from session journal operations.
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("invalid record {seq}: {reason}")]
    InvalidRecord { seq: u64, reason: String },
}

/// Append-only journal store for one session.
pub struct SessionStore {
    session_id: SessionId,
    path: PathBuf,
}

fn last_line(file: &mut std::fs::File, end: u64) -> std::io::Result<Vec<u8>> {
    let mut start = end;
    let mut buffer = [0; 4096];
    while start > 0 {
        let len = start.min(buffer.len() as u64) as usize;
        start -= len as u64;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buffer[..len])?;
        if let Some(i) = buffer[..len].iter().rposition(|&byte| byte == b'\n') {
            start += i as u64 + 1;
            break;
        }
    }
    file.seek(SeekFrom::Start(start))?;
    let mut line = vec![0; (end - start) as usize];
    file.read_exact(&mut line)?;
    Ok(line)
}

impl SessionStore {
    /// Open (creating if needed) the journal for `session_id` under `sessions_dir`.
    pub fn open(sessions_dir: &Path, session_id: SessionId) -> Result<Self, SessionError> {
        std::fs::create_dir_all(sessions_dir)?;
        let path = sessions_dir.join(session_id.journal_file_name());
        Ok(Self { session_id, path })
    }

    /// The journal path (for tests and diagnostics).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append a record; assigns and returns its sequence number.
    pub fn append(&mut self, mut record: SessionRecord) -> Result<u64, SessionError> {
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)?;
        file.lock()?;
        record.seq = self.next_sequence(&mut file)?;
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        file.write_all(&line)?;
        file.sync_all()?;
        Ok(record.seq)
    }

    fn next_sequence(&self, file: &mut std::fs::File) -> Result<u64, SessionError> {
        let mut end = file.metadata()?.len();
        if end == 0 {
            return Ok(0);
        }
        file.seek(SeekFrom::Start(end - 1))?;
        let mut byte = [0];
        file.read_exact(&mut byte)?;
        if byte[0] != b'\n' {
            let tail = last_line(file, end)?;
            if serde_json::from_slice::<SessionRecord>(&tail).is_ok() {
                file.write_all(b"\n")?;
                end += 1;
            } else {
                let backup = self
                    .path
                    .with_extension(format!("{}.partial", uuid::Uuid::new_v4()));
                let mut options = std::fs::OpenOptions::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut saved = options.create_new(true).write(true).open(&backup)?;
                saved.write_all(&tail)?;
                saved.sync_all()?;
                end -= tail.len() as u64;
                file.set_len(end)?;
                eprintln!("saved incomplete journal record to {}", backup.display());
            }
        }
        while end > 0 {
            let line = last_line(file, end - 1)?;
            end -= line.len() as u64 + 1;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            #[derive(Deserialize)]
            struct Header {
                seq: u64,
            }
            let header: Header = serde_json::from_slice(&line)?;
            return header
                .seq
                .checked_add(1)
                .ok_or_else(|| SessionError::InvalidRecord {
                    seq: header.seq,
                    reason: "sequence overflow".into(),
                });
        }
        Ok(0)
    }

    pub fn append_turn(
        &mut self,
        messages: &[Message],
        events: &[AgentEvent],
        model: &str,
        reset: bool,
    ) -> Result<u64, SessionError> {
        let complete = events
            .last()
            .is_some_and(|e| e.kind == EventKind::TurnCompleted);
        let kind = if complete {
            SessionRecordKind::Turn
        } else {
            SessionRecordKind::Meta
        };
        let mut record = SessionRecord::new(&self.session_id, kind);
        record.model = Some(model.to_owned());
        let mut messages = messages.to_vec();
        for message in &mut messages {
            message
                .blocks
                .retain(|block| !matches!(block, ContentBlock::Reasoning { .. }));
        }
        record.extra = Some(serde_json::json!({
            "messages": messages, "events": events, "reset": reset
        }));
        self.append(record)
    }

    /// Convenience: append a full transcript snapshot as a checkpoint record.
    pub fn checkpoint(&mut self, transcript: &Transcript) -> Result<u64, SessionError> {
        let mut record = SessionRecord::new(&self.session_id, SessionRecordKind::Checkpoint);
        record.extra = Some(serde_json::to_value(transcript)?);
        self.append(record)
    }

    /// Read all valid records (skips a torn trailing line safely).
    pub fn read_all(&self) -> Result<Vec<SessionRecord>, SessionError> {
        let file = std::fs::File::open(&self.path)?;
        file.lock_shared()?;
        let mut reader = BufReader::new(file);
        let mut out = Vec::new();
        let mut line = Vec::new();
        let mut index = 0;
        while reader.read_until(b'\n', &mut line)? != 0 {
            index += 1;
            if !line.iter().all(u8::is_ascii_whitespace) {
                match serde_json::from_slice(&line) {
                    Ok(record) => out.push(record),
                    Err(_) if !line.ends_with(b"\n") => {
                        eprintln!(
                            "skipping incomplete journal record in {}",
                            self.path.display()
                        );
                    }
                    Err(err) => {
                        return Err(SessionError::InvalidRecord {
                            seq: index,
                            reason: err.to_string(),
                        });
                    }
                }
            }
            line.clear();
        }
        Ok(out)
    }

    /// Rebuild the in-memory transcript from message-shaped records.
    pub fn load_transcript(&self) -> Result<Transcript, SessionError> {
        let records = self.read_all()?;
        let mut transcript = Transcript::default();
        for record in &records {
            match record.kind {
                SessionRecordKind::Turn | SessionRecordKind::Checkpoint => {
                    let extra =
                        record
                            .extra
                            .as_ref()
                            .ok_or_else(|| SessionError::InvalidRecord {
                                seq: record.seq,
                                reason: "missing transcript".into(),
                            })?;
                    if record.kind == SessionRecordKind::Checkpoint || extra["reset"] == true {
                        transcript.messages.clear();
                    }
                    let turn: Transcript = Transcript::deserialize(extra)?;
                    transcript.messages.extend(turn.messages);
                }
                SessionRecordKind::Message => {
                    if let (Some(role), Some(content)) = (&record.role, &record.content) {
                        let message = match role.as_str() {
                            "system" => crate::message::Message::system(content.clone()),
                            "assistant" => crate::message::Message::assistant(
                                content.clone(),
                                None,
                                Vec::new(),
                            ),
                            "tool" => crate::message::Message::tool_result(
                                record.call_id.clone().unwrap_or_default(),
                                record.tool.clone().unwrap_or_default(),
                                content.clone(),
                                false,
                            ),
                            _ => crate::message::Message::user(content.clone()),
                        };
                        transcript.push(message);
                    }
                }
                SessionRecordKind::ToolCall => {
                    if let (Some(call_id), Some(arguments)) = (&record.call_id, &record.arguments) {
                        let name = record.tool.clone().unwrap_or_default();
                        transcript.push(crate::message::Message::assistant(
                            String::new(),
                            None,
                            vec![crate::message::ToolCall {
                                id: call_id.clone(),
                                name,
                                arguments: arguments.clone(),
                            }],
                        ));
                    }
                }
                SessionRecordKind::ToolResult => {
                    if let (Some(call_id), Some(result)) = (&record.call_id, &record.result) {
                        transcript.push(crate::message::Message::tool_result(
                            call_id.clone(),
                            record.tool.clone().unwrap_or_default(),
                            result
                                .get("output")
                                .and_then(JsonValue::as_str)
                                .map(str::to_owned)
                                .unwrap_or_else(|| result.to_string()),
                            result
                                .get("is_error")
                                .and_then(JsonValue::as_bool)
                                .unwrap_or(false),
                        ));
                    }
                }
                _ => {}
            }
        }
        Ok(transcript)
    }
}

impl SessionRecord {
    /// Build a new record with required fields filled in.
    pub fn new(session_id: &SessionId, kind: SessionRecordKind) -> Self {
        Self {
            seq: 0,
            timestamp: SystemTime::now(),
            kind,
            session_id: session_id.clone(),
            role: None,
            content: None,
            tool: None,
            call_id: None,
            arguments: None,
            result: None,
            model: None,
            extra: None,
        }
    }
}

/// Metadata describing a resumable session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Stable, workspace-derived identifier (serialized as its canonical string).
    pub id: SessionId,
    /// Human-facing name (first user message, truncated).
    pub name: String,
    /// Creation time (UTC).
    pub created_at: SystemTime,
    /// Last modification time (UTC).
    pub updated_at: SystemTime,
    /// Number of stored events.
    pub event_count: u64,
    /// Number of stored assistant messages.
    pub message_count: u64,
    /// Model used for the most recent assistant message, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
}

impl SessionInfo {
    /// Derive the info record from the stored JSONL content.
    pub fn from_records(records: &[SessionRecord]) -> Self {
        let (event_count, message_count, last_model, updated_at) = records.iter().fold(
            (
                0_u64,
                0_u64,
                None,
                records
                    .first()
                    .map(|r| r.timestamp)
                    .unwrap_or(SystemTime::now()),
            ),
            |(events, messages, model, updated), record| {
                let events = events + 1;
                let messages = messages
                    + match record.kind {
                        SessionRecordKind::Message => 1,
                        SessionRecordKind::Turn => record
                            .extra
                            .as_ref()
                            .and_then(|e| e["messages"].as_array())
                            .map_or(0, |m| m.len() as u64),
                        _ => 0,
                    };
                let model = match &record.model {
                    Some(name)
                        if matches!(
                            record.kind,
                            SessionRecordKind::Message | SessionRecordKind::Turn
                        ) =>
                    {
                        Some(name.clone())
                    }
                    _ => model,
                };
                (events, messages, model, record.timestamp.max(updated))
            },
        );
        let name = records
            .iter()
            .find_map(|record| match record.kind {
                SessionRecordKind::Turn => {
                    record.extra.as_ref()?["messages"][0]["blocks"][0]["text"].as_str()
                }
                SessionRecordKind::Message if record.role.as_deref() == Some("user") => {
                    record.content.as_deref()
                }
                _ => None,
            })
            .unwrap_or("spackle session")
            .chars()
            .take(60)
            .collect();
        Self {
            id: records[0].session_id.clone(),
            name,
            created_at: records[0].timestamp,
            updated_at,
            event_count,
            message_count,
            last_model,
        }
    }
}

/// Resolve the platform directories for session storage.
#[derive(Debug, Clone)]
pub struct SessionPaths {
    /// Directory containing per-session journals.
    pub sessions_dir: PathBuf,
    /// Directory for checkpoints.
    pub checkpoints_dir: PathBuf,
}

impl SessionPaths {
    /// Build from an explicit state directory (used by tests and overrides).
    pub fn from_state_dir(state_dir: impl Into<PathBuf>) -> Self {
        let state_dir = state_dir.into();
        Self {
            sessions_dir: state_dir.join("sessions"),
            checkpoints_dir: state_dir.join("checkpoints"),
        }
    }

    /// Journal path for a session.
    pub fn journal_path(&self, session: &SessionId) -> PathBuf {
        self.sessions_dir.join(session.journal_file_name())
    }
}

/// The product name, re-exported for path construction.
#[must_use]
pub fn product_name() -> &'static str {
    PRODUCT_NAME
}

/// A bounded queue of recent records (for loop detection over the journal).
#[derive(Debug, Clone)]
pub struct RecentWindow {
    window: VecDeque<SessionRecord>,
    capacity: usize,
}

impl RecentWindow {
    pub fn new(capacity: usize) -> Self {
        Self {
            window: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn push(&mut self, record: SessionRecord) {
        if self.window.len() == self.capacity {
            self.window.pop_front();
        }
        self.window.push_back(record);
    }

    pub fn iter(&self) -> impl Iterator<Item = &SessionRecord> {
        self.window.iter()
    }

    pub fn len(&self) -> usize {
        self.window.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.window.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_workspace_same_id() {
        let a = SessionId::from_workspace(Path::new("/tmp/some/workspace"));
        let b = SessionId::from_workspace(Path::new("/tmp/some/workspace"));
        assert_eq!(a, b);
    }

    #[test]
    fn different_workspace_different_id() {
        let a = SessionId::from_workspace(Path::new("/tmp/workspace-a"));
        let b = SessionId::from_workspace(Path::new("/tmp/workspace-b"));
        assert_ne!(a, b);
    }

    #[test]
    fn id_has_stable_shape() {
        let id = SessionId::from_workspace(Path::new("/tmp/whatever"));
        let raw = id.as_str();
        assert!(raw.starts_with("ws-"), "{raw}");
        let hex = raw.strip_prefix("ws-").expect("prefix");
        assert_eq!(hex.len(), 16, "{hex}");
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn journal_file_name_ends_in_jsonl() {
        let id = SessionId::from_workspace(Path::new("/tmp/x"));
        assert!(id.journal_file_name().ends_with(".jsonl"));
    }

    #[test]
    fn append_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::from_workspace(Path::new("/tmp/ws"));
        let mut store = SessionStore::open(dir.path(), id.clone()).unwrap();
        let mut rec = SessionRecord::new(&id, SessionRecordKind::Message);
        rec.role = Some("user".into());
        rec.content = Some("hello".into());
        store.append(rec).unwrap();

        let mut rec = SessionRecord::new(&id, SessionRecordKind::Message);
        rec.role = Some("assistant".into());
        rec.content = Some("hi there".into());
        rec.model = Some("qwen3.8-27b-local".into());
        store.append(rec).unwrap();

        let records = store.read_all().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].seq, 0);
        assert_eq!(records[1].seq, 1);

        let info = SessionInfo::from_records(&records);
        assert_eq!(info.event_count, 2);
        assert_eq!(info.message_count, 2);
        assert_eq!(info.name, "hello");
        assert_eq!(info.last_model.as_deref(), Some("qwen3.8-27b-local"));
    }

    #[test]
    fn resume_preserves_tool_batches_and_ignores_failed_turns() {
        use crate::message::ToolCall;
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::from_workspace(dir.path());
        let mut store = SessionStore::open(dir.path(), id.clone()).unwrap();
        let done = [AgentEvent::turn_completed(id.as_str(), 2)];
        let calls: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|id| ToolCall {
                id: id.to_owned(),
                name: "read_file".into(),
                arguments: serde_json::json!({"path": id}),
            })
            .collect();
        let turn = vec![
            Message::user("inspect"),
            Message::assistant(
                "reading".into(),
                Some("private thoughts".into()),
                calls.clone(),
            ),
            Message::tool_result("a".into(), "read_file".into(), "first".into(), false),
            Message::tool_result("b".into(), "read_file".into(), "second".into(), true),
            Message::assistant("done".into(), None, vec![]),
        ];
        store.append_turn(&turn, &done, "test", true).unwrap();
        store
            .append_turn(
                &turn[..2],
                &[AgentEvent::turn_failed(id.as_str(), "error")],
                "test",
                false,
            )
            .unwrap();
        let prior = store.load_transcript().unwrap();
        assert_eq!(prior.messages.len(), 5);
        assert_eq!(prior.messages[1].tool_calls(), calls);
        assert_eq!(prior.messages[3].blocks, turn[3].blocks);
        assert!(
            !std::fs::read_to_string(store.path())
                .unwrap()
                .contains("private thoughts")
        );
        let info = SessionInfo::from_records(&store.read_all().unwrap());
        assert_eq!(info.name, "inspect");
        assert_eq!(info.message_count, 5);
        store.append_turn(&turn, &done, "test", false).unwrap();
        assert_eq!(store.load_transcript().unwrap().messages.len(), 10);
        store.append_turn(&turn, &done, "test", true).unwrap();
        assert_eq!(store.load_transcript().unwrap().messages.len(), 5);
        store.checkpoint(&Transcript::default()).unwrap();
        assert!(store.load_transcript().unwrap().messages.is_empty());
    }

    #[test]
    fn resume_continues_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::from_workspace(Path::new("/tmp/ws"));
        {
            let mut store = SessionStore::open(dir.path(), id.clone()).unwrap();
            let mut rec = SessionRecord::new(&id, SessionRecordKind::Message);
            rec.content = Some("x".into());
            store.append(rec).unwrap();
        }
        let mut store = SessionStore::open(dir.path(), id.clone()).unwrap();
        assert_eq!(
            store
                .append(SessionRecord::new(&id, SessionRecordKind::Meta))
                .unwrap(),
            1
        );
    }

    #[test]
    fn torn_trailing_line_is_skipped_with_warning() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::from_workspace(Path::new("/tmp/ws"));
        let mut store = SessionStore::open(dir.path(), id.clone()).unwrap();
        let mut rec = SessionRecord::new(&id, SessionRecordKind::Message);
        rec.content = Some("ok".into());
        store.append(rec).unwrap();
        // Simulate a torn write: append a partial JSON line without newline.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(store.path())
            .unwrap();
        file.write_all(b"{\"seq\": 1, \"kind\": \"message\"")
            .unwrap();

        let records = store.read_all().unwrap();
        assert_eq!(records.len(), 1);
        drop(file);
        let seq = store
            .append(SessionRecord::new(&id, SessionRecordKind::Meta))
            .unwrap();
        assert_eq!(seq, 1);
        assert_eq!(store.read_all().unwrap().len(), 2);
        let backup = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "partial"))
            .unwrap();
        assert!(
            std::fs::read_to_string(backup)
                .unwrap()
                .starts_with("{\"seq\": 1")
        );
    }

    #[test]
    fn independent_handles_preserve_large_unterminated_records() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::from_workspace(dir.path());
        let mut first = SessionStore::open(dir.path(), id.clone()).unwrap();
        let mut second = SessionStore::open(dir.path(), id.clone()).unwrap();
        let mut rec = SessionRecord::new(&id, SessionRecordKind::Message);
        rec.content = Some("δ".repeat(5000));
        first.append(rec).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(first.path())
            .unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        assert_eq!(
            second
                .append(SessionRecord::new(&id, SessionRecordKind::Meta))
                .unwrap(),
            1
        );
        assert_eq!(
            first
                .append(SessionRecord::new(&id, SessionRecordKind::Meta))
                .unwrap(),
            2
        );
        let records = first.read_all().unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].content.as_deref().unwrap().chars().count(), 5000);
    }
}
