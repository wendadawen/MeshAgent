//! SQLite 行映射、表结构与枚举编解码。

use mesh_protocol::{Event, EventEnvelope, Session};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::sqlite::SqliteRow;
use sqlx::{Executor, FromRow, Row, Sqlite, SqlitePool};

#[cfg(test)]
pub(super) use super::schema::{SCHEMA, SCHEMA_VERSION, init_schema_with};
pub(super) use super::schema::{ensure_indexes, init_or_verify_schema, verify_integrity};
use crate::storage::{AgentProfile, StoreError};

macro_rules! sqlite_row {
    ($cols_const:ident, $name:ident { $first:ident : $first_ty:ty $(, $field:ident : $ty:ty)* $(,)? }) => {
        pub(super) const $cols_const: &str =
            concat!(stringify!($first) $(, ", ", stringify!($field))*);

        #[derive(Debug)]
        pub(super) struct $name {
            pub(super) $first: $first_ty,
            $(pub(super) $field: $ty,)*
        }

        impl<'r> FromRow<'r, SqliteRow> for $name {
            fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
                Ok(Self {
                    $first: row.try_get(stringify!($first))?,
                    $($field: row.try_get(stringify!($field))?,)*
                })
            }
        }
    };
}

sqlite_row!(SESSION_COLS, SessionRow {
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
});

sqlite_row!(EVENT_COLS, EventRow {
    seq: i64,
    ts: i64,
    session_id: Option<String>,
    payload_json: String,
});

sqlite_row!(COLLAB_TURN_COLS, CollabTurnRow {
    turn_id: String,
    parent_id: String,
    child_id: String,
    round: i64,
    status: String,
    start_seq: Option<i64>,
    end_seq: Option<i64>,
    error: Option<String>,
    handled_at: Option<i64>,
    created_at: i64,
    finished_at: Option<i64>,
});

// 含凭证哈希的完整 Link 列（仅鉴权查询使用）。
pub(super) const LINK_COLS: &str = "id, name, token_hash, paired_at, last_seen_at";

// 对外展示用的 Link 列，不投影 `token_hash`。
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
        Event::BgTasksChanged => return None,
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

pub(super) fn is_unique_violation(err: &sqlx::Error) -> bool {
    if let Some(db_err) = err.as_database_error()
        && db_err.is_unique_violation()
    {
        return true;
    }
    err.to_string().contains("UNIQUE constraint failed")
}

/// 容错读取 `meta.value`：当值被损坏为 `BLOB` 等非 UTF-8 文本类型时记录告警并按缺失处理。
pub(super) async fn get_meta_lossy(
    pool: &SqlitePool,
    key: &str,
) -> Result<Option<String>, StoreError> {
    let row = sqlx::query("SELECT value FROM meta WHERE key = ?1")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(query_err)?;
    let Some(row) = row else {
        return Ok(None);
    };
    match row.try_get::<String, _>("value") {
        Ok(val) => Ok(Some(val)),
        Err(err) => {
            tracing::warn!(key, "meta 值类型损坏，按缺失处理：{err}");
            Ok(None)
        }
    }
}

pub(super) async fn write_session_tx(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    session: &Session,
) -> Result<(), StoreError> {
    write_session(&mut **tx, session).await?;
    if session.agent_models.is_empty() {
        return Ok(());
    }
    let existing_json: Option<(Option<String>,)> =
        sqlx::query_as("SELECT agent_profiles_json FROM sessions WHERE id = ?")
            .bind(&session.id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(query_err)?;
    let mut profiles: Vec<AgentProfile> = match existing_json.and_then(|(raw,)| raw) {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).map_err(codec_err)?,
        _ => Vec::new(),
    };
    for (&provider, pref) in &session.agent_models {
        if let Some(slot) = profiles.iter_mut().find(|p| p.provider == provider) {
            slot.model = pref.model.clone();
            slot.effort = pref.effort.clone();
            slot.fast = pref.fast;
            slot.thinking = pref.thinking;
            slot.context_tier = pref.context_tier.clone();
        } else {
            profiles.push(AgentProfile {
                provider,
                model: pref.model.clone(),
                effort: pref.effort.clone(),
                fast: pref.fast,
                thinking: pref.thinking,
                context_tier: pref.context_tier.clone(),
                external_id: None,
                last_seq: 0,
            });
        }
    }
    let merged_json = serde_json::to_string(&profiles).map_err(codec_err)?;
    sqlx::query("UPDATE sessions SET agent_profiles_json = ? WHERE id = ?")
        .bind(merged_json)
        .bind(&session.id)
        .execute(&mut **tx)
        .await
        .map_err(query_err)?;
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
    .map_err(|err| {
        let msg = err.to_string();
        if msg.contains("database or disk is full") || msg.contains("SQLITE_FULL") {
            StoreError::Query(format!(
                "事件写入失败：可能是磁盘已满或事件序号 events.seq 已达到上限 i64::MAX ({msg})"
            ))
        } else {
            query_err(err)
        }
    })?;
    let seq = as_u64(result.last_insert_rowid(), "seq")?;
    Ok(EventEnvelope {
        seq,
        ts,
        session_id: session_id.map(str::to_owned),
        event: prepared.event,
    })
}

/// 单条事件落盘：先在库外完成附件编码与落盘，再执行 SQL 写入；写入失败或异步取消时回收本次新建附件。
pub(super) async fn write_event(
    pool: &sqlx::SqlitePool,
    tracker: &super::attachments::BlobTracker,
    attachments_dir: Option<&std::path::Path>,
    session_id: Option<&str>,
    event: Event,
) -> Result<EventEnvelope, StoreError> {
    let mut prepared =
        super::attachments::encode_for_storage(pool, tracker, attachments_dir, event).await?;
    let cleanup = super::attachments::BlobCleanupGuard::new(
        pool.clone(),
        tracker.clone(),
        attachments_dir.map(std::path::Path::to_owned),
        std::mem::take(&mut prepared.created_blobs),
        std::mem::take(&mut prepared.blob_guards),
    );
    match insert_prepared_event(pool, session_id, prepared).await {
        Ok(env) => {
            cleanup.commit();
            Ok(env)
        }
        Err(err) => {
            cleanup.rollback().await;
            Err(err)
        }
    }
}
