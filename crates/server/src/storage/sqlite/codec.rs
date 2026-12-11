//! SQLite 行映射、表结构与枚举编解码。

use mesh_protocol::{Event, EventEnvelope, LinkInfo, LinkLevel, Session, SessionRoster};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::FromRow;

use crate::storage::traits::{StoreError, StoredLink};

pub(super) const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS meta (\
        key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS sessions (\
        id TEXT PRIMARY KEY, title TEXT NOT NULL, provider TEXT NOT NULL, \
        model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, \
        status TEXT NOT NULL, external_id TEXT, parent_id TEXT, \
        archived INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, pinned_at INTEGER, context_used INTEGER, \
        context_limit INTEGER NOT NULL DEFAULT 0, \
        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
        effort TEXT, fast INTEGER NOT NULL DEFAULT 0, thinking INTEGER NOT NULL DEFAULT 0, \
        context_tier TEXT, \
        worktree_branch TEXT, worktree_base_branch TEXT, roster_row_id TEXT, roster_json TEXT)",
    "CREATE TABLE IF NOT EXISTS events (\
        seq INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, \
        session_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events(session_id, seq)",
    "CREATE INDEX IF NOT EXISTS idx_events_session_type_seq ON events(session_id, event_type, seq)",
    "CREATE INDEX IF NOT EXISTS idx_events_type_ts ON events(event_type, ts)",
    "CREATE TABLE IF NOT EXISTS links (\
        id TEXT PRIMARY KEY, name TEXT NOT NULL, level TEXT NOT NULL, \
        token_hash TEXT NOT NULL UNIQUE, paired_at INTEGER NOT NULL, \
        last_seen_at INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS external_mcps (\
        name TEXT PRIMARY KEY, payload_json TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS workspace_file_grants (\
        session_id TEXT NOT NULL, path TEXT NOT NULL, PRIMARY KEY (session_id, path))",
];

pub(super) const SESSION_COLS: &str = "id, title, provider, model, effort, fast, thinking, context_tier, cwd, permission, \
    status, external_id, parent_id, worktree_branch, worktree_base_branch, roster_row_id, roster_json, archived, unread, pinned_at, \
    context_used, context_limit, created_at, updated_at";

pub(super) const UPSERT_SESSION_SQL: &str = "INSERT INTO sessions (id, title, provider, model, effort, fast, thinking, context_tier, cwd, \
    permission, status, external_id, parent_id, worktree_branch, worktree_base_branch, roster_row_id, roster_json, \
    archived, unread, pinned_at, context_used, context_limit, created_at, updated_at) \
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
    ON CONFLICT(id) DO UPDATE SET \
    title = excluded.title, provider = excluded.provider, model = excluded.model, \
    effort = excluded.effort, fast = excluded.fast, thinking = excluded.thinking, context_tier = excluded.context_tier, cwd = excluded.cwd, \
    permission = excluded.permission, status = excluded.status, \
    external_id = excluded.external_id, \
    parent_id = excluded.parent_id, worktree_branch = excluded.worktree_branch, \
    worktree_base_branch = excluded.worktree_base_branch, \
    roster_row_id = excluded.roster_row_id, roster_json = excluded.roster_json, archived = excluded.archived, \
    unread = excluded.unread, pinned_at = excluded.pinned_at, \
    context_used = excluded.context_used, context_limit = excluded.context_limit, \
    created_at = excluded.created_at, updated_at = excluded.updated_at";

#[derive(Debug, FromRow)]
pub(super) struct SessionRow {
    id: String,
    title: String,
    provider: String,
    model: String,
    effort: Option<String>,
    fast: i64,
    thinking: i64,
    context_tier: Option<String>,
    cwd: String,
    permission: String,
    status: String,
    external_id: Option<String>,
    parent_id: Option<String>,
    worktree_branch: Option<String>,
    worktree_base_branch: Option<String>,
    roster_row_id: Option<String>,
    roster_json: Option<String>,
    archived: i64,
    unread: i64,
    pinned_at: Option<i64>,
    context_used: Option<i64>,
    context_limit: i64,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, FromRow)]
pub(super) struct EventRow {
    seq: i64,
    ts: i64,
    session_id: Option<String>,
    payload_json: String,
}

#[derive(Debug, FromRow)]
pub(super) struct LinkRow {
    id: String,
    name: String,
    level: String,
    token_hash: String,
    paired_at: i64,
    last_seen_at: i64,
}

pub(super) fn query_err(err: sqlx::Error) -> StoreError {
    StoreError::Query(err.to_string())
}

pub(super) fn codec_err(err: serde_json::Error) -> StoreError {
    StoreError::Codec(err.to_string())
}

pub(super) fn event_type_name(event: &Event) -> &'static str {
    match event {
        Event::HubInvalidated { .. } => "hub_invalidated",
        Event::SessionUpdated { .. } => "session_updated",
        Event::UserMessage { .. } => "user_message",
        Event::QueueUpdated { .. } => "queue_updated",
        Event::TurnStarted { .. } => "turn_started",
        Event::TextDelta { .. } => "text_delta",
        Event::ThinkingDelta { .. } => "thinking_delta",
        Event::ToolStarted { .. } => "tool_started",
        Event::ToolFinished { .. } => "tool_finished",
        Event::ApprovalRequested { .. } => "approval_requested",
        Event::ApprovalResolved { .. } => "approval_resolved",
        Event::QuestionRequested { .. } => "question_requested",
        Event::QuestionResolved { .. } => "question_resolved",
        Event::RequestEscalated { .. } => "request_escalated",
        Event::SessionCleared => "session_cleared",
        Event::AgentSwitched { .. } => "agent_switched",
        Event::ContextUpdated { .. } => "context_updated",
        Event::TurnFinished { .. } => "turn_finished",
        Event::TerminalOutput { .. } => "terminal_output",
        Event::TerminalExited { .. } => "terminal_exited",
        Event::WebScreencastFrame { .. } => "web_screencast_frame",
        Event::WebDownloadRequested { .. } => "web_download_requested",
        Event::WebPreviewFailed { .. } => "web_preview_failed",
        Event::WebTargetsChanged { .. } => "web_targets_changed",
        Event::BgTasksChanged => "bg_tasks_changed",
    }
}

pub(super) fn enum_token<T: Serialize>(value: &T) -> Result<String, StoreError> {
    match serde_json::to_value(value).map_err(codec_err)? {
        serde_json::Value::String(text) => Ok(text),
        _ => Err(StoreError::Codec("枚举编码结果不是字符串".into())),
    }
}

pub(super) fn parse_enum<T: DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    serde_json::from_value(serde_json::Value::String(text.to_owned())).map_err(codec_err)
}

pub(super) fn as_i64(value: u64, label: &str) -> Result<i64, StoreError> {
    i64::try_from(value).map_err(|_| StoreError::Codec(format!("{label}超出存储范围")))
}

pub(super) fn as_u64(value: i64, label: &str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::Codec(format!("{label}数值无效")))
}

pub(super) fn opt_i64(value: Option<u64>, label: &str) -> Result<Option<i64>, StoreError> {
    value.map(|item| as_i64(item, label)).transpose()
}

pub(super) fn opt_u64(value: Option<i64>, label: &str) -> Result<Option<u64>, StoreError> {
    value.map(|item| as_u64(item, label)).transpose()
}

pub(super) fn like_pattern(query: &str) -> String {
    let mut escaped = String::new();
    for ch in query.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    format!("%{escaped}%")
}

impl SessionRow {
    pub(super) fn into_session(self) -> Result<Session, StoreError> {
        let cwd = (!self.cwd.trim().is_empty()).then_some(self.cwd);
        let roster: SessionRoster = match self.roster_json.as_deref() {
            Some(raw) if !raw.trim().is_empty() => serde_json::from_str(raw).map_err(codec_err)?,
            _ => SessionRoster::default(),
        };
        Ok(Session {
            id: self.id,
            title: self.title,
            provider: parse_enum(&self.provider)?,
            model: self.model,
            effort: self.effort,
            fast: self.fast != 0,
            thinking: self.thinking != 0,
            context_tier: self.context_tier,
            cwd,
            permission: parse_enum(&self.permission)?,
            status: parse_enum(&self.status)?,
            external_id: self.external_id,
            parent_id: self.parent_id,
            worktree_branch: self.worktree_branch,
            worktree_base_branch: self.worktree_base_branch,
            roster_row_id: self.roster_row_id,
            roster,
            archived: self.archived != 0,
            unread: self.unread != 0,
            pinned_at: self.pinned_at,
            context_used: opt_u64(self.context_used, "context_used")?,
            context_limit: as_u64(self.context_limit, "context_limit")?,
            process_alive: false,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

impl EventRow {
    pub(super) fn into_envelope(self) -> Result<EventEnvelope, StoreError> {
        Ok(EventEnvelope {
            seq: as_u64(self.seq, "seq")?,
            ts: self.ts,
            session_id: self.session_id,
            event: serde_json::from_str(&self.payload_json).map_err(codec_err)?,
        })
    }
}

impl LinkRow {
    pub(super) fn into_stored(self) -> Result<StoredLink, StoreError> {
        let level: LinkLevel = parse_enum(&self.level)?;
        Ok(StoredLink {
            info: LinkInfo {
                id: self.id,
                name: self.name,
                level,
                paired_at: self.paired_at,
                last_seen_at: self.last_seen_at,
            },
            token_hash: self.token_hash,
        })
    }
}
