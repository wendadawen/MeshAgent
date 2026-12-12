//! SQLite 行映射、表结构与枚举编解码。

use mesh_protocol::{Event, EventEnvelope, LinkInfo, LinkLevel, Session, SessionRoster};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::{Executor, FromRow, Sqlite, SqlitePool};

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
        context_tier TEXT, agent_profiles_json TEXT, handoff_after_seq INTEGER, \
        worktree_branch TEXT, worktree_base_branch TEXT, roster_row_id TEXT, roster_json TEXT, \
        auto_continue_paused INTEGER NOT NULL DEFAULT 0)",
    "CREATE INDEX IF NOT EXISTS idx_sessions_parent_id ON sessions(parent_id)",
    "CREATE TABLE IF NOT EXISTS collab_turns (\
        turn_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL, child_id TEXT NOT NULL, \
        round INTEGER NOT NULL, status TEXT NOT NULL, start_seq INTEGER, end_seq INTEGER, \
        error TEXT, handled_at INTEGER, created_at INTEGER NOT NULL, finished_at INTEGER)",
    "CREATE INDEX IF NOT EXISTS idx_collab_turns_parent \
        ON collab_turns(parent_id, created_at, round, turn_id)",
    "CREATE INDEX IF NOT EXISTS idx_collab_turns_parent_child \
        ON collab_turns(parent_id, child_id, created_at, round, turn_id)",
    "CREATE INDEX IF NOT EXISTS idx_collab_turns_running \
        ON collab_turns(status) WHERE status = 'running'",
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

pub(super) const SESSION_COLS: &str = "id, title, provider, model, effort, fast, thinking, context_tier, agent_profiles_json, handoff_after_seq, cwd, permission, \
    status, external_id, parent_id, worktree_branch, worktree_base_branch, roster_row_id, roster_json, archived, unread, pinned_at, \
    context_used, context_limit, created_at, updated_at";

pub(super) const UPSERT_SESSION_SQL: &str = "INSERT INTO sessions (id, title, provider, model, effort, fast, thinking, context_tier, agent_profiles_json, handoff_after_seq, cwd, \
    permission, status, external_id, parent_id, worktree_branch, worktree_base_branch, roster_row_id, roster_json, \
    archived, unread, pinned_at, context_used, context_limit, created_at, updated_at) \
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
    ON CONFLICT(id) DO UPDATE SET \
    title = excluded.title, provider = excluded.provider, model = excluded.model, \
    effort = excluded.effort, fast = excluded.fast, thinking = excluded.thinking, context_tier = excluded.context_tier, cwd = excluded.cwd, \
    agent_profiles_json = excluded.agent_profiles_json, handoff_after_seq = excluded.handoff_after_seq, \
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
    agent_profiles_json: Option<String>,
    handoff_after_seq: Option<i64>,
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
        Event::CollabTurnUpdated { .. } => "collab_turn_updated",
        Event::ChildArchiveFailed { .. } => "child_archive_failed",
        Event::NativeAgentsUpdated { .. } => "native_agents_updated",
        Event::UserMessage { .. } => "user_message",
        Event::UserSteered { .. } => "user_steered",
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
            agent_profiles: self
                .agent_profiles_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(codec_err)?,
            handoff_after_seq: opt_u64(self.handoff_after_seq, "handoff_after_seq")?,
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

pub(super) async fn migrate_legacy_sessions(pool: &SqlitePool) -> Result<(), StoreError> {
    let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(sessions)")
            .fetch_all(pool)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
    for (name, ddl) in [
        ("roster_json", "TEXT"),
        ("worktree_base_branch", "TEXT"),
        ("pinned_at", "INTEGER"),
        ("unread", "INTEGER NOT NULL DEFAULT 0"),
        ("context_tier", "TEXT"),
        ("agent_profiles_json", "TEXT"),
        ("auto_continue_paused", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !cols.iter().any(|col| col.1 == name) {
            sqlx::query(&format!("ALTER TABLE sessions ADD COLUMN {name} {ddl}"))
                .execute(pool)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        }
    }
    if !cols.iter().any(|col| col.1 == "handoff_after_seq") {
        let mut tx = pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_err)?;
        sqlx::query("ALTER TABLE sessions ADD COLUMN handoff_after_seq INTEGER")
            .execute(&mut *tx)
            .await
            .map_err(query_err)?;
        sqlx::query(
            "UPDATE sessions AS s SET handoff_after_seq = 0 WHERE (
                SELECT e.event_type FROM events e WHERE e.session_id = s.id
                AND (e.event_type IN ('agent_switched', 'session_cleared')
                    OR (e.event_type = 'turn_finished' AND json_extract(e.payload_json, '$.ok')))
                ORDER BY e.seq DESC LIMIT 1
             ) = 'agent_switched'",
        )
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;
        tx.commit().await.map_err(query_err)?;
    }
    if cols.iter().any(|col| col.1 == "side_of") {
        let _ = sqlx::query("DROP INDEX IF EXISTS idx_sessions_active_side_of")
            .execute(pool)
            .await;
        let _ = sqlx::query("UPDATE sessions SET archived = 1 WHERE side_of IS NOT NULL")
            .execute(pool)
            .await;
    }
    Ok(())
}

pub(super) async fn write_session<'a>(
    db: impl Executor<'a, Database = Sqlite>,
    session: &'a Session,
) -> Result<(), StoreError> {
    let provider = enum_token(&session.provider)?;
    let permission = enum_token(&session.permission)?;
    let status = enum_token(&session.status)?;
    let archived: i64 = if session.archived { 1 } else { 0 };
    let unread: i64 = if session.unread { 1 } else { 0 };
    let fast: i64 = if session.fast { 1 } else { 0 };
    let thinking: i64 = if session.thinking { 1 } else { 0 };
    let cwd = session.cwd.as_deref().unwrap_or("");
    let roster_json = (!session.roster.is_empty())
        .then(|| serde_json::to_string(&session.roster))
        .transpose()
        .map_err(codec_err)?;
    sqlx::query(UPSERT_SESSION_SQL)
        .bind(&session.id)
        .bind(&session.title)
        .bind(provider)
        .bind(&session.model)
        .bind(&session.effort)
        .bind(fast)
        .bind(thinking)
        .bind(&session.context_tier)
        .bind(
            session
                .agent_profiles
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(codec_err)?,
        )
        .bind(opt_i64(session.handoff_after_seq, "handoff_after_seq")?)
        .bind(cwd)
        .bind(permission)
        .bind(status)
        .bind(&session.external_id)
        .bind(&session.parent_id)
        .bind(&session.worktree_branch)
        .bind(&session.worktree_base_branch)
        .bind(&session.roster_row_id)
        .bind(roster_json)
        .bind(archived)
        .bind(unread)
        .bind(session.pinned_at)
        .bind(opt_i64(session.context_used, "context_used")?)
        .bind(as_i64(session.context_limit, "context_limit")?)
        .bind(session.created_at)
        .bind(session.updated_at)
        .execute(db)
        .await
        .map_err(query_err)?;
    Ok(())
}

pub(super) async fn write_event<'a>(
    db: impl Executor<'a, Database = Sqlite>,
    session_id: Option<&'a str>,
    event: Event,
) -> Result<EventEnvelope, StoreError> {
    if matches!(
        event,
        Event::WebScreencastFrame { .. }
            | Event::WebDownloadRequested { .. }
            | Event::WebPreviewFailed { .. }
            | Event::WebTargetsChanged { .. }
            | Event::BgTasksChanged
    ) {
        return Err(StoreError::Codec("瞬态工作区事件禁止写入持久事件流".into()));
    }
    let ts = chrono::Utc::now().timestamp_millis();
    let event_type = event_type_name(&event);
    let payload = serde_json::to_string(&event).map_err(codec_err)?;
    let result = sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (?, ?, ?, ?)",
    )
    .bind(ts)
    .bind(session_id)
    .bind(event_type)
    .bind(payload)
    .execute(db)
    .await
    .map_err(query_err)?;
    let seq = as_u64(result.last_insert_rowid(), "seq")?;
    Ok(EventEnvelope {
        seq,
        ts,
        session_id: session_id.map(str::to_owned),
        event,
    })
}
