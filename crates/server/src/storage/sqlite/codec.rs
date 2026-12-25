//! SQLite 行映射、表结构与枚举编解码。

use mesh_protocol::{Event, EventEnvelope, Session};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::sqlite::SqliteRow;
use sqlx::{Connection, Executor, FromRow, Row, Sqlite, SqliteConnection};

pub(super) use super::rows::{
    COLLAB_TURN_COLS, CollabTurnRow, EVENT_COLS, EventRow, LINK_COLS, LINK_INFO_COLS, LinkInfoRow,
    LinkRow, SESSION_COLS, SessionRow,
};
use crate::storage::{AgentProfile, StoreError};

pub(super) const SCHEMA_VERSION: i64 = 4;

fn schema_table_columns<'a>(stmts: &[&'a str]) -> Vec<(&'a str, Vec<&'a str>)> {
    stmts
        .iter()
        .filter_map(|stmt| {
            let rest = stmt.trim().strip_prefix("CREATE TABLE ")?;
            let (table, body) = rest.split_once('(')?;
            let cols = body
                .trim_end()
                .strip_suffix(')')?
                .split(',')
                .filter_map(|def| def.split_whitespace().next())
                .collect();
            Some((table.trim(), cols))
        })
        .collect()
}

pub(super) const CREATE_BLOB_REFS_INDEX_SQL: &str = "CREATE INDEX IF NOT EXISTS idx_events_blob_refs ON events(seq) \
     WHERE event_type IN ('user_message', 'user_steered', 'queue_updated') \
       AND instr(payload_json, 'mesh-blob:sha256:') > 0";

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
    CREATE_BLOB_REFS_INDEX_SQL,
    "CREATE TABLE links (\
        id TEXT PRIMARY KEY, name TEXT NOT NULL, \
        token_hash TEXT NOT NULL UNIQUE, paired_at INTEGER NOT NULL, \
        last_seen_at INTEGER NOT NULL)",
    "CREATE TABLE external_mcps (\
        name TEXT PRIMARY KEY, payload_json TEXT NOT NULL)",
];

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
        | Event::WebAgentPointer { .. }
        | Event::WebDialogOpening { .. }
        | Event::WebSelectMenu { .. }
        | Event::WebFileChooser { .. }
        | Event::WebPreviewFailed { .. }
        | Event::WebTargetsChanged { .. }
        | Event::BgTasksChanged => return None,
    })
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct VariantErr(String);

impl serde::ser::Error for VariantErr {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

/// 零堆分配提取 unit 枚举变体的 serde 名称，消除 `serde_json::Value::String` 中间分配。
struct UnitVariantSer;

macro_rules! reject_ser {
    ($($name:ident($($arg:ty),*) -> $ret:ty),* $(,)?) => {
        $(
            fn $name(self, $(_: $arg),*) -> Result<$ret, Self::Error> {
                Err(VariantErr("枚举编码结果不是字符串".into()))
            }
        )*
    };
}

impl serde::Serializer for UnitVariantSer {
    type Ok = &'static str;
    type Error = VariantErr;
    type SerializeSeq = serde::ser::Impossible<&'static str, VariantErr>;
    type SerializeTuple = serde::ser::Impossible<&'static str, VariantErr>;
    type SerializeTupleStruct = serde::ser::Impossible<&'static str, VariantErr>;
    type SerializeTupleVariant = serde::ser::Impossible<&'static str, VariantErr>;
    type SerializeMap = serde::ser::Impossible<&'static str, VariantErr>;
    type SerializeStruct = serde::ser::Impossible<&'static str, VariantErr>;
    type SerializeStructVariant = serde::ser::Impossible<&'static str, VariantErr>;

    reject_ser!(
        serialize_bool(bool) -> Self::Ok,
        serialize_i8(i8) -> Self::Ok,
        serialize_i16(i16) -> Self::Ok,
        serialize_i32(i32) -> Self::Ok,
        serialize_i64(i64) -> Self::Ok,
        serialize_u8(u8) -> Self::Ok,
        serialize_u16(u16) -> Self::Ok,
        serialize_u32(u32) -> Self::Ok,
        serialize_u64(u64) -> Self::Ok,
        serialize_f32(f32) -> Self::Ok,
        serialize_f64(f64) -> Self::Ok,
        serialize_char(char) -> Self::Ok,
        serialize_str(&str) -> Self::Ok,
        serialize_bytes(&[u8]) -> Self::Ok,
        serialize_none() -> Self::Ok,
        serialize_unit() -> Self::Ok,
        serialize_unit_struct(&'static str) -> Self::Ok,
        serialize_seq(Option<usize>) -> Self::SerializeSeq,
        serialize_tuple(usize) -> Self::SerializeTuple,
        serialize_tuple_struct(&'static str, usize) -> Self::SerializeTupleStruct,
        serialize_tuple_variant(&'static str, u32, &'static str, usize) -> Self::SerializeTupleVariant,
        serialize_map(Option<usize>) -> Self::SerializeMap,
        serialize_struct(&'static str, usize) -> Self::SerializeStruct,
        serialize_struct_variant(&'static str, u32, &'static str, usize) -> Self::SerializeStructVariant,
    );

    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        Ok(variant)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, _: &T) -> Result<Self::Ok, Self::Error> {
        Err(VariantErr("枚举编码结果不是字符串".into()))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: &T,
    ) -> Result<Self::Ok, Self::Error> {
        Err(VariantErr("枚举编码结果不是字符串".into()))
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<Self::Ok, Self::Error> {
        Err(VariantErr("枚举编码结果不是字符串".into()))
    }
}

pub(super) fn enum_token<T: Serialize>(value: &T) -> Result<&'static str, StoreError> {
    value
        .serialize(UnitVariantSer)
        .map_err(|err| StoreError::Codec(err.0))
}

pub(super) fn parse_enum<T: DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    use serde::de::IntoDeserializer as _;
    let de: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
        text.into_deserializer();
    T::deserialize(de).map_err(|err| StoreError::Codec(err.to_string()))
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
            auto_compact_threshold: None,
            process_alive: false,
            pending_summary: None,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

impl EventRow {
    pub(super) fn decode(self) -> Option<EventEnvelope> {
        let seq = self.seq;
        self.into_envelope().unwrap_or_else(|err| {
            tracing::warn!(seq, "跳过无法解码的历史事件：{err}");
            None
        })
    }

    fn into_envelope(self) -> Result<Option<EventEnvelope>, StoreError> {
        let event = serde_json::from_str::<Event>(&self.payload_json).map_err(codec_err)?;
        Ok(Some(EventEnvelope {
            seq: as_u64(self.seq, "seq")?,
            ts: self.ts,
            session_id: self.session_id,
            event,
        }))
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
        let required = schema_table_columns(SCHEMA);
        let missing: Vec<&str> = required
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
        for (table, required_cols) in &required {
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

/// 为既有 v4 库补齐增量无损索引（如外置附件引用部分索引）。
pub(super) async fn ensure_indexes(pool: &sqlx::SqlitePool) -> Result<(), StoreError> {
    sqlx::query(CREATE_BLOB_REFS_INDEX_SQL)
        .execute(pool)
        .await
        .map_err(|err| StoreError::Init(format!("初始化附件引用索引失败: {err}")))?;
    Ok(())
}

pub(super) async fn init_schema_with(
    conn: &mut SqliteConnection,
    stmts: &[&str],
) -> Result<(), StoreError> {
    // 先只读检查，拒绝旧库或未知版本时不开启写事务、不改写原文件。
    if matches!(inspect_schema(conn).await?, SchemaState::ReadyV4) {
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

/// 纯 SQL 写入已预编码的事件（不含磁盘 I/O 与 base64 解码，供事务内直接调用）。
pub(super) async fn insert_prepared_event<'a>(
    db: impl Executor<'a, Database = Sqlite>,
    session_id: Option<&'a str>,
    prepared: super::attachments::PreparedEvent,
) -> Result<EventEnvelope, StoreError> {
    let ts = crate::util::now_ms();
    let result = sqlx::query(
        "INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (?, ?, ?, ?)",
    )
    .bind(ts)
    .bind(session_id)
    .bind(prepared.event_type)
    .bind(prepared.payload)
    .execute(db)
    .await
    .map_err(query_err)?;
    let seq = as_u64(result.last_insert_rowid(), "seq")?;
    Ok(EventEnvelope {
        seq,
        ts,
        session_id: session_id.map(str::to_owned),
        event: prepared.event,
    })
}

/// 单条事件落盘：先在库外完成附件编码与落盘，再执行 SQL 写入；写入失败立即回收本次新建附件。
pub(super) async fn write_event(
    pool: &sqlx::SqlitePool,
    tracker: &super::attachments::BlobTracker,
    attachments_dir: Option<&std::path::Path>,
    session_id: Option<&str>,
    event: Event,
) -> Result<EventEnvelope, StoreError> {
    let mut prepared =
        super::attachments::encode_for_storage(pool, tracker, attachments_dir, event).await?;
    let created_blobs = std::mem::take(&mut prepared.created_blobs);
    let blob_guards = std::mem::take(&mut prepared.blob_guards);
    let res = insert_prepared_event(pool, session_id, prepared).await;
    drop(blob_guards);
    match res {
        Ok(env) => Ok(env),
        Err(err) => {
            super::attachments::cleanup_unreferenced_blobs(
                pool,
                tracker,
                attachments_dir,
                &created_blobs,
            )
            .await;
            Err(err)
        }
    }
}
