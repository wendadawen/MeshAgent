//! 存量 v4 库兼容：历史事件格式升级与旧结构一次性瘦身。

use mesh_protocol::Event;
use sqlx::SqliteConnection;

use super::codec::codec_err;
use crate::storage::traits::StoreError;

/// 旧版 v4 库的一次性瘦身完成标记（存于 `meta` 表）。
const LEGACY_CLEANUP_META_KEY: &str = "legacy_v4_cleanup_done";

pub(super) enum LegacyEvent {
    Skip,
    Mapped(Event),
    Unknown,
}

/// 兼容存量 v4 数据库里的历史事件：跳过已退役类型，升级旧 `context_updated(clear)` 与旧单题 `question_requested`。
pub(super) fn decode_legacy_event(raw: &str) -> Result<LegacyEvent, StoreError> {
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

pub(super) fn is_empty_question(event: &Event) -> bool {
    matches!(event, Event::QuestionRequested { request } if request.items.is_empty())
}

/// 同代 v4 存量库平滑瘦身（保持 `user_version = 4` 不变、零数据清空），完成后以 `meta` 标记只执行一次：
/// - 安全移除已废弃的高写放大索引 `idx_events_type_ts`；
/// - 若 `links` 表仍残留已退役的 `level` 列则原地删列，避免新写入触发 `NOT NULL` 约束失败。
pub(super) async fn cleanup_legacy_v4_artifacts(
    conn: &mut SqliteConnection,
) -> Result<(), StoreError> {
    let init_err = |err: sqlx::Error| StoreError::Init(err.to_string());
    let done: Option<String> = sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
        .bind(LEGACY_CLEANUP_META_KEY)
        .fetch_optional(&mut *conn)
        .await
        .map_err(init_err)?;
    if done.is_some() {
        return Ok(());
    }
    sqlx::query("DROP INDEX IF EXISTS idx_events_type_ts")
        .execute(&mut *conn)
        .await
        .map_err(init_err)?;
    let link_cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
        sqlx::query_as("PRAGMA table_info(links)")
            .fetch_all(&mut *conn)
            .await
            .map_err(init_err)?;
    if link_cols.iter().any(|col| col.1 == "level") {
        sqlx::query("ALTER TABLE links DROP COLUMN level")
            .execute(&mut *conn)
            .await
            .map_err(init_err)?;
    }
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, '1') \
         ON CONFLICT(key) DO UPDATE SET value = '1'",
    )
    .bind(LEGACY_CLEANUP_META_KEY)
    .execute(&mut *conn)
    .await
    .map_err(init_err)?;
    Ok(())
}
