//! SQLite 行映射、表结构与枚举编解码。

use mesh_protocol::{Event, EventEnvelope, LinkInfo, Session};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::sqlite::SqliteRow;
use sqlx::{Connection, Executor, FromRow, Row, Sqlite, SqliteConnection};

use super::legacy::{self, LegacyEvent, decode_legacy_event, is_empty_question};
use crate::storage::traits::{AgentProfile, StoreError, StoredLink};

pub(super) const SCHEMA_VERSION: i64 = 4;

const REQUIRED_TABLE_COLUMNS: &[(&str, &[&str])] = &[
    ("meta", &["key", "value"]),
    (
        "sessions",
        &[
            "id",
            "title",
            "provider",
            "model",
            "cwd",
            "permission",
            "status",
            "external_id",
            "parent_id",
            "archived",
            "unread",
            "pinned_at",
            "context_used",
            "context_limit",
            "created_at",
            "updated_at",
            "effort",
            "fast",
            "thinking",
            "context_tier",
            "agent_profiles_json",
            "auto_continue_paused",
        ],
    ),
    (
        "collab_turns",
        &[
            "turn_id",
            "parent_id",
            "child_id",
            "round",
            "status",
            "start_seq",
            "end_seq",
            "error",
            "handled_at",
            "created_at",
            "finished_at",
        ],
    ),
    (
        "events",
        &["seq", "ts", "session_id", "event_type", "payload_json"],
    ),
    (
        "links",
        &["id", "name", "token_hash", "paired_at", "last_seen_at"],
    ),
    ("external_mcps", &["name", "payload_json"]),
];

pub(super) const SCHEMA: &[&str] = &[
    "CREATE TABLE meta (\
        key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE sessions (\
        id TEXT PRIMARY KEY, title TEXT NOT NULL, provider TEXT NOT NULL, \
        model TEXT NOT NULL, cwd TEXT NOT NULL, permission TEXT NOT NULL, \
        status TEXT NOT NULL, external_id TEXT, parent_id TEXT, \
        archived INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, pinned_at INTEGER, context_used INTEGER, \
        context_limit INTEGER NOT NULL DEFAULT 0, \
        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, \
        effort TEXT, fast INTEGER NOT NULL DEFAULT 0, thinking INTEGER NOT NULL DEFAULT 0, \
        context_tier TEXT, agent_profiles_json TEXT, \
        auto_continue_paused INTEGER NOT NULL DEFAULT 0)",
    "CREATE INDEX idx_sessions_parent_id ON sessions(parent_id)",
    "CREATE TABLE collab_turns (\
        turn_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL, child_id TEXT NOT NULL, \
        round INTEGER NOT NULL, status TEXT NOT NULL, start_seq INTEGER, end_seq INTEGER, \
        error TEXT, handled_at INTEGER, created_at INTEGER NOT NULL, finished_at INTEGER)",
    "CREATE INDEX idx_collab_turns_parent \
        ON collab_turns(parent_id, created_at, round, turn_id)",
    "CREATE INDEX idx_collab_turns_parent_child \
        ON collab_turns(parent_id, child_id, created_at, round, turn_id)",
    "CREATE INDEX idx_collab_turns_running \
        ON collab_turns(status) WHERE status = 'running'",
    "CREATE TABLE events (\
        seq INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, \
        session_id TEXT, event_type TEXT NOT NULL, payload_json TEXT NOT NULL)",
    "CREATE INDEX idx_events_session_seq ON events(session_id, seq)",
    "CREATE INDEX idx_events_session_type_seq ON events(session_id, event_type, seq)",
    "CREATE TABLE links (\
        id TEXT PRIMARY KEY, name TEXT NOT NULL, \
        token_hash TEXT NOT NULL UNIQUE, paired_at INTEGER NOT NULL, \
        last_seen_at INTEGER NOT NULL)",
    "CREATE TABLE external_mcps (\
        name TEXT PRIMARY KEY, payload_json TEXT NOT NULL)",
];

pub(super) const SESSION_COLS: &str = "id, title, provider, model, effort, fast, thinking, context_tier, agent_profiles_json, cwd, permission, \
    status, external_id, parent_id, archived, unread, pinned_at, \
    context_used, context_limit, created_at, updated_at";

/// 含凭证哈希的完整 Link 列（仅鉴权查询使用）。
pub(super) const LINK_COLS: &str = "id, name, token_hash, paired_at, last_seen_at";

/// 对外展示用的 Link 列，不投影 `token_hash`。
pub(super) const LINK_INFO_COLS: &str = "id, name, last_seen_at";

pub(super) const UPSERT_SESSION_SQL: &str = "INSERT INTO sessions (id, title, provider, model, effort, fast, thinking, context_tier, cwd, \
    permission, status, external_id, parent_id, \
    archived, unread, pinned_at, context_used, context_limit, created_at, updated_at) \
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
    ON CONFLICT(id) DO UPDATE SET \
    title = excluded.title, provider = excluded.provider, model = excluded.model, \
    effort = excluded.effort, fast = excluded.fast, thinking = excluded.thinking, context_tier = excluded.context_tier, cwd = excluded.cwd, \
    permission = excluded.permission, status = excluded.status, \
    external_id = excluded.external_id, \
    parent_id = excluded.parent_id, archived = excluded.archived, \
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
    cwd: String,
    permission: String,
    status: String,
    external_id: Option<String>,
    parent_id: Option<String>,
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
    pub(super) seq: i64,
    ts: i64,
    session_id: Option<String>,
    payload_json: String,
}

#[derive(Debug, FromRow)]
pub(super) struct LinkRow {
    id: String,
    name: String,
    token_hash: String,
    paired_at: i64,
    last_seen_at: i64,
}

#[derive(Debug, FromRow)]
pub(super) struct LinkInfoRow {
    id: String,
    name: String,
    last_seen_at: i64,
}

impl From<LinkInfoRow> for LinkInfo {
    fn from(row: LinkInfoRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            last_seen_at: row.last_seen_at,
        }
    }
}

pub(super) fn query_err(err: sqlx::Error) -> StoreError {
    StoreError::Query(err.to_string())
}

pub(super) fn codec_err(err: serde_json::Error) -> StoreError {
    StoreError::Codec(err.to_string())
}

pub(super) fn event_type_name(event: &Event) -> Option<&'static str> {
    Some(match event {
        Event::HubInvalidated { .. } => "hub_invalidated",
        Event::SessionUpdated { .. } => "session_updated",
        Event::CollabTurnUpdated { .. } => "collab_turn_updated",
        Event::UserMessage { .. } => "user_message",
        Event::UserSteered { .. } => "user_steered",
        Event::QueueUpdated { .. } => "queue_updated",
        Event::TurnStarted { .. } => "turn_started",
        Event::TextDelta { .. } => "text_delta",
        Event::ThinkingDelta { .. } => "thinking_delta",
        Event::StreamRollback { .. } => "stream_rollback",
        Event::ToolStarted { .. } => "tool_started",
        Event::ToolFinished { .. } => "tool_finished",
        Event::ApprovalRequested { .. } => "approval_requested",
        Event::ApprovalResolved { .. } => "approval_resolved",
        Event::QuestionRequested { .. } => "question_requested",
        Event::QuestionResolved { .. } => "question_resolved",
        Event::RequestEscalated { .. } => "request_escalated",
        Event::AgentSwitched { .. } => "agent_switched",
        Event::ContextUpdated { .. } => "context_updated",
        Event::TurnFinished { .. } => "turn_finished",
        Event::WebScreencastFrame { .. }
        | Event::WebPreviewFailed { .. }
        | Event::WebTargetsChanged { .. }
        | Event::BgTasksChanged => return None,
    })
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

/// 列表查询的逐行容错解码：单行损坏（类型不符、枚举未知等）只记录告警并跳过，不拖垮整次列表与启动。
pub(super) fn decode_session_rows(rows: Vec<SqliteRow>) -> Vec<Session> {
    rows.into_iter()
        .filter_map(|row| {
            let decoded = SessionRow::from_row(&row)
                .map_err(query_err)
                .and_then(SessionRow::into_session);
            match decoded {
                Ok(session) => Some(session),
                Err(err) => {
                    let id: Option<String> = row.try_get("id").ok();
                    tracing::warn!(
                        session_id = id.as_deref().unwrap_or("?"),
                        "跳过无法解码的会话行：{err}"
                    );
                    None
                }
            }
        })
        .collect()
}

impl SessionRow {
    pub(super) fn into_session(self) -> Result<Session, StoreError> {
        let cwd = (!self.cwd.trim().is_empty()).then_some(self.cwd);
        let profiles: Vec<AgentProfile> = self
            .agent_profiles_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(codec_err)?
            .unwrap_or_default();
        let agent_models = profiles
            .into_iter()
            .map(|p| (p.provider, p.to_model_pref()))
            .collect();
        Ok(Session {
            id: self.id,
            title: self.title,
            provider: parse_enum(&self.provider)?,
            model: self.model,
            effort: self.effort,
            fast: self.fast != 0,
            thinking: self.thinking != 0,
            context_tier: self.context_tier,
            agent_models,
            cwd,
            permission: parse_enum(&self.permission)?,
            status: parse_enum(&self.status)?,
            external_id: self.external_id,
            parent_id: self.parent_id,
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
    pub(super) fn into_envelope(
        self,
        attachments_dir: Option<&std::path::Path>,
    ) -> Result<Option<EventEnvelope>, StoreError> {
        // 空题目的 `question_requested` 与解码失败一并交给旧格式兼容分支；兼容失败时保留原解析结果。
        let parsed = serde_json::from_str::<Event>(&self.payload_json);
        let mut event = match parsed {
            Ok(ev) if !is_empty_question(&ev) => ev,
            fallback => match decode_legacy_event(&self.payload_json)? {
                LegacyEvent::Skip => return Ok(None),
                LegacyEvent::Mapped(ev) => ev,
                LegacyEvent::Unknown => fallback.map_err(codec_err)?,
            },
        };
        // 旧队列快照也只回放图片元数据，避免补齐时重新加载大图并撑破帧上限。
        if let Event::QueueUpdated { queue } = &mut event {
            for image in queue.iter_mut().flat_map(|item| &mut item.images) {
                image.data_base64 = String::new();
            }
        } else {
            super::attachments::hydrate_event(attachments_dir, &mut event);
        }
        Ok(Some(EventEnvelope {
            seq: as_u64(self.seq, "seq")?,
            ts: self.ts,
            session_id: self.session_id,
            event,
        }))
    }
}

pub(super) fn decode_envelopes(
    rows: Vec<EventRow>,
    attachments_dir: Option<&std::path::Path>,
) -> Result<Vec<EventEnvelope>, StoreError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let seq = row.seq;
        match row.into_envelope(attachments_dir) {
            Ok(Some(env)) => out.push(env),
            Ok(None) => {}
            Err(err) => tracing::warn!(seq, "跳过无法解码的历史事件：{err}"),
        }
    }
    Ok(out)
}

impl From<LinkRow> for StoredLink {
    fn from(row: LinkRow) -> Self {
        Self {
            info: LinkInfo {
                id: row.id,
                name: row.name,
                last_seen_at: row.last_seen_at,
            },
            token_hash: row.token_hash,
            paired_at: row.paired_at,
        }
    }
}

enum SchemaState {
    ReadyV4,
    Empty,
}

async fn inspect_schema(conn: &mut SqliteConnection) -> Result<SchemaState, StoreError> {
    let version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    if version == SCHEMA_VERSION {
        let existing: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(&mut *conn)
                .await
                .map_err(|err| StoreError::Init(err.to_string()))?;
        let missing: Vec<&str> = REQUIRED_TABLE_COLUMNS
            .iter()
            .map(|(table, _)| *table)
            .filter(|name| !existing.iter().any(|row| row == name))
            .collect();
        if !missing.is_empty() {
            return Err(StoreError::Init(format!(
                "数据库版本为 v{SCHEMA_VERSION} 但缺少必要表（{}），禁止自动覆写；请检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）",
                missing.join(", ")
            )));
        }
        for (table, required_cols) in REQUIRED_TABLE_COLUMNS {
            let pragma = format!("PRAGMA table_info({table})");
            let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
                sqlx::query_as(&pragma)
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(|err| StoreError::Init(err.to_string()))?;
            let missing_cols: Vec<&str> = required_cols
                .iter()
                .copied()
                .filter(|col| !cols.iter().any(|info| info.1 == *col))
                .collect();
            if !missing_cols.is_empty() {
                return Err(StoreError::Init(format!(
                    "数据库版本为 v{SCHEMA_VERSION} 但表 {table} 缺少必要列（{}），禁止自动覆写；请检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）",
                    missing_cols.join(", ")
                )));
            }
        }
        return Ok(SchemaState::ReadyV4);
    }
    if version != 0 {
        return Err(StoreError::Init(format!(
            "不支持的数据库版本 user_version = {version}（仅支持 v{SCHEMA_VERSION}），禁止自动迁移或覆写；请更新程序或更换全新的数据目录（--data-dir / MESHAGENT_HOME）"
        )));
    }
    let object_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    if object_count > 0 {
        return Err(StoreError::Init(format!(
            "检测到非空且无版本号的旧版数据库（user_version = 0），v{SCHEMA_VERSION} 不再自动迁移或覆写旧数据；请更换全新的数据目录（--data-dir / MESHAGENT_HOME）后重试"
        )));
    }
    Ok(SchemaState::Empty)
}

/// 校验同代 v4 库或对空库执行单事务原子建表并标记 `PRAGMA user_version = 4`。
pub(super) async fn init_or_verify_schema(conn: &mut SqliteConnection) -> Result<(), StoreError> {
    init_schema_with(conn, SCHEMA).await
}

pub(super) async fn init_schema_with(
    conn: &mut SqliteConnection,
    stmts: &[&str],
) -> Result<(), StoreError> {
    // 先只读检查，拒绝旧库或未知版本时不开启写事务、不改写原文件。
    if matches!(inspect_schema(conn).await?, SchemaState::ReadyV4) {
        legacy::cleanup_legacy_v4_artifacts(conn).await?;
        return Ok(());
    }

    // 空库在单次 BEGIN IMMEDIATE 事务内二次核对、建表并写入 user_version = 4。
    let mut tx = conn
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    if matches!(inspect_schema(&mut tx).await?, SchemaState::ReadyV4) {
        tx.commit()
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
        legacy::cleanup_legacy_v4_artifacts(conn).await?;
        return Ok(());
    }
    for stmt in stmts {
        sqlx::query(stmt)
            .execute(&mut *tx)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
    }
    sqlx::query(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
        .execute(&mut *tx)
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    tx.commit()
        .await
        .map_err(|err| StoreError::Init(err.to_string()))?;
    Ok(())
}

pub(super) async fn write_session<'a>(
    db: impl Executor<'a, Database = Sqlite>,
    session: &'a Session,
) -> Result<(), StoreError> {
    let provider = enum_token(&session.provider)?;
    let permission = enum_token(&session.permission)?;
    let status = enum_token(&session.status)?;
    let archived = i64::from(session.archived);
    let unread = i64::from(session.unread);
    let fast = i64::from(session.fast);
    let thinking = i64::from(session.thinking);
    let cwd = session.cwd.as_deref().unwrap_or("");
    sqlx::query(UPSERT_SESSION_SQL)
        .bind(&session.id)
        .bind(&session.title)
        .bind(provider)
        .bind(&session.model)
        .bind(&session.effort)
        .bind(fast)
        .bind(thinking)
        .bind(&session.context_tier)
        .bind(cwd)
        .bind(permission)
        .bind(status)
        .bind(&session.external_id)
        .bind(&session.parent_id)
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
    attachments_dir: Option<&std::path::Path>,
    session_id: Option<&'a str>,
    event: Event,
) -> Result<EventEnvelope, StoreError> {
    let Some(event_type) = event_type_name(&event) else {
        return Err(StoreError::Codec("瞬态工作区事件禁止写入持久事件流".into()));
    };
    let ts = chrono::Utc::now().timestamp_millis();
    let stored = super::attachments::externalize_for_storage(attachments_dir, &event)?;
    let payload = serde_json::to_string(stored.as_ref().unwrap_or(&event)).map_err(codec_err)?;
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
