//! SQLite 行映射、表结构与枚举编解码。

use mesh_protocol::{Event, EventEnvelope, LinkInfo, Session};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::{Connection, Executor, FromRow, Sqlite, SqliteConnection};

use crate::storage::traits::{AgentProfile, StoreError, StoredLink};

pub(super) const SCHEMA_VERSION: i64 = 4;

const REQUIRED_TABLES: &[&str] = &[
    "meta",
    "sessions",
    "collab_turns",
    "events",
    "links",
    "external_mcps",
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

enum LegacyEvent {
    Skip,
    Mapped(Event),
    Unknown,
}

/// 兼容存量 v4 数据库里的历史事件：跳过已退役类型，升级旧 `context_updated(clear)` 与旧单题 `question_requested`。
fn decode_legacy_event(raw: &str) -> Result<LegacyEvent, StoreError> {
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(LegacyEvent::Unknown);
    };
    let Some(kind) = val.get("type").and_then(serde_json::Value::as_str) else {
        return Ok(LegacyEvent::Unknown);
    };
    if matches!(
        kind,
        "session_cleared" | "native_agents_updated" | "child_archive_failed"
    ) {
        return Ok(LegacyEvent::Skip);
    }
    if kind == "context_updated"
        && val.get("reset").and_then(serde_json::Value::as_str) == Some("clear")
    {
        if let Some(obj) = val.as_object_mut() {
            obj.insert("reset".into(), serde_json::Value::String("switch".into()));
        }
        return serde_json::from_value(val)
            .map(LegacyEvent::Mapped)
            .map_err(codec_err);
    }
    if kind == "question_requested"
        && let Some(req) = val
            .get_mut("request")
            .and_then(serde_json::Value::as_object_mut)
        && req
            .get("items")
            .and_then(serde_json::Value::as_array)
            .is_none_or(Vec::is_empty)
    {
        let prompt = req
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned();
        let options = req
            .get("options")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        req.insert(
            "items".into(),
            serde_json::json!([{
                "id": "q-0",
                "prompt": prompt,
                "options": options,
                "multi_select": false
            }]),
        );
        return serde_json::from_value(val)
            .map(LegacyEvent::Mapped)
            .map_err(codec_err);
    }
    Ok(LegacyEvent::Unknown)
}

impl EventRow {
    pub(super) fn into_envelope(
        self,
        attachments_dir: Option<&std::path::Path>,
    ) -> Result<Option<EventEnvelope>, StoreError> {
        let mut event: Event = match serde_json::from_str(&self.payload_json) {
            Ok(Event::QuestionRequested { ref request }) if request.items.is_empty() => {
                match decode_legacy_event(&self.payload_json)? {
                    LegacyEvent::Mapped(ev) => ev,
                    _ => serde_json::from_str(&self.payload_json).map_err(codec_err)?,
                }
            }
            Ok(ev) => ev,
            Err(err) => match decode_legacy_event(&self.payload_json)? {
                LegacyEvent::Skip => return Ok(None),
                LegacyEvent::Mapped(ev) => ev,
                LegacyEvent::Unknown => return Err(codec_err(err)),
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
        let missing: Vec<&str> = REQUIRED_TABLES
            .iter()
            .copied()
            .filter(|name| !existing.iter().any(|row| row == name))
            .collect();
        if !missing.is_empty() {
            return Err(StoreError::Init(format!(
                "数据库版本为 v{SCHEMA_VERSION} 但缺少必要表（{}），禁止自动覆写；请检查或更换全新的数据目录（--data-dir / MESHAGENT_HOME）",
                missing.join(", ")
            )));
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
        cleanup_legacy_v4_artifacts(conn).await?;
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
        cleanup_legacy_v4_artifacts(conn).await?;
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
    let archived: i64 = if session.archived { 1 } else { 0 };
    let unread: i64 = if session.unread { 1 } else { 0 };
    let fast: i64 = if session.fast { 1 } else { 0 };
    let thinking: i64 = if session.thinking { 1 } else { 0 };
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

/// 同代 v4 存量库平滑瘦身（保持 `user_version = 4` 不变、零数据清空）：
/// - 安全移除已废弃的高写放大索引 `idx_events_type_ts`；
/// - 若 `links` 表仍残留已退役的 `level` 列则原地删列，避免新写入触发 `NOT NULL` 约束失败。
async fn cleanup_legacy_v4_artifacts(conn: &mut SqliteConnection) -> Result<(), StoreError> {
    let has_dead_idx: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_events_type_ts'",
    )
    .fetch_optional(&mut *conn)
    .await
    .map_err(|err| StoreError::Init(err.to_string()))?;
    if has_dead_idx.is_some() {
        sqlx::query("DROP INDEX IF EXISTS idx_events_type_ts")
            .execute(&mut *conn)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
    }
    let link_cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(links)")
            .fetch_all(&mut *conn)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
    if link_cols.iter().any(|col| col.1 == "level") {
        sqlx::query("ALTER TABLE links DROP COLUMN level")
            .execute(&mut *conn)
            .await
            .map_err(|err| StoreError::Init(err.to_string()))?;
    }
    Ok(())
}
