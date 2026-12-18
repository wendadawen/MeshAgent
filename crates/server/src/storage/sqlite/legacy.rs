//! 存量 v4 库兼容：历史事件格式升级与旧结构一次性瘦身。

use mesh_protocol::Event;
use serde_json::Value;
use sqlx::{Connection, SqliteConnection};

use super::codec::codec_err;
use crate::storage::traits::StoreError;

/// 旧版 v4 库的一次性瘦身完成标记（存于 `meta` 表）。
const LEGACY_CLEANUP_META_KEY: &str = "legacy_v4_cleanup_done";
/// 旧版 Cursor 会话与配置的一次性清理标记（存于 `meta` 表）。
const CURSOR_CLEANUP_META_KEY: &str = "legacy_cursor_cleanup_v1";
const CURSOR_PROVIDER: &str = "cursor";
const PROVIDER_MAP_META_KEYS: &[&str] = &["enabled_models", "delegated_models", "hub_auto_compact"];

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

/// 清理已退役的 Cursor 历史会话、关联事件、协作记录与配置键（单事务原子且幂等，保持 `user_version = 4`）。
pub(super) async fn cleanup_cursor_artifacts(
    conn: &mut SqliteConnection,
) -> Result<(), StoreError> {
    let init_err = |err: sqlx::Error| StoreError::Init(err.to_string());
    let done: Option<String> = sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
        .bind(CURSOR_CLEANUP_META_KEY)
        .fetch_optional(&mut *conn)
        .await
        .map_err(init_err)?;
    if done.is_some() {
        return Ok(());
    }

    let mut tx = conn.begin_with("BEGIN IMMEDIATE").await.map_err(init_err)?;
    let done_in_tx: Option<String> = sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
        .bind(CURSOR_CLEANUP_META_KEY)
        .fetch_optional(&mut *tx)
        .await
        .map_err(init_err)?;
    if done_in_tx.is_some() {
        tx.commit().await.map_err(init_err)?;
        return Ok(());
    }

    delete_cursor_sessions_and_relations(&mut tx, init_err).await?;
    scrub_cursor_agent_profiles(&mut tx, init_err).await?;
    scrub_cursor_events(&mut tx, init_err).await?;
    scrub_cursor_meta(&mut tx, init_err).await?;

    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, '1') \
         ON CONFLICT(key) DO UPDATE SET value = '1'",
    )
    .bind(CURSOR_CLEANUP_META_KEY)
    .execute(&mut *tx)
    .await
    .map_err(init_err)?;
    tx.commit().await.map_err(init_err)?;
    Ok(())
}

async fn delete_cursor_sessions_and_relations(
    tx: &mut SqliteConnection,
    init_err: fn(sqlx::Error) -> StoreError,
) -> Result<(), StoreError> {
    // 递归找出全部 Cursor 会话及其子孙会话，先删关联事件和协作轮次，最后删会话本身。
    const CTE: &str = "WITH RECURSIVE removed(id) AS (\
        SELECT id FROM sessions WHERE provider = ? \
        UNION \
        SELECT s.id FROM sessions s JOIN removed r ON s.parent_id = r.id\
    ) ";
    for sql in [
        format!("{CTE}DELETE FROM events WHERE session_id IN (SELECT id FROM removed)"),
        format!(
            "{CTE}DELETE FROM collab_turns \
             WHERE parent_id IN (SELECT id FROM removed) OR child_id IN (SELECT id FROM removed)"
        ),
        format!("{CTE}DELETE FROM sessions WHERE id IN (SELECT id FROM removed)"),
    ] {
        sqlx::query(&sql)
            .bind(CURSOR_PROVIDER)
            .execute(&mut *tx)
            .await
            .map_err(init_err)?;
    }
    Ok(())
}

async fn scrub_cursor_agent_profiles(
    tx: &mut SqliteConnection,
    init_err: fn(sqlx::Error) -> StoreError,
) -> Result<(), StoreError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, agent_profiles_json FROM sessions \
         WHERE agent_profiles_json IS NOT NULL AND instr(agent_profiles_json, 'cursor') > 0",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(init_err)?;
    for (id, raw) in rows {
        let Ok(Value::Array(mut items)) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let before = items.len();
        items.retain(|item| item.get("provider").and_then(Value::as_str) != Some(CURSOR_PROVIDER));
        if items.len() == before {
            continue;
        }
        let next = if items.is_empty() {
            None
        } else {
            serde_json::to_string(&items).ok()
        };
        sqlx::query("UPDATE sessions SET agent_profiles_json = ? WHERE id = ?")
            .bind(next)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(init_err)?;
    }
    Ok(())
}

async fn scrub_cursor_events(
    tx: &mut SqliteConnection,
    init_err: fn(sqlx::Error) -> StoreError,
) -> Result<(), StoreError> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT seq, event_type, payload_json FROM events \
         WHERE event_type IN ('agent_switched', 'turn_finished', 'session_updated') \
         AND instr(payload_json, 'cursor') > 0",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(init_err)?;
    for (seq, event_type, raw) in rows {
        let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        match event_type.as_str() {
            "agent_switched"
                if val.get("to_provider").and_then(Value::as_str) == Some(CURSOR_PROVIDER) =>
            {
                sqlx::query("DELETE FROM events WHERE seq = ?")
                    .bind(seq)
                    .execute(&mut *tx)
                    .await
                    .map_err(init_err)?;
            }
            "turn_finished"
                if val.get("provider").and_then(Value::as_str) == Some(CURSOR_PROVIDER) =>
            {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("provider".into(), Value::Null);
                    if let Ok(encoded) = serde_json::to_string(&val) {
                        sqlx::query("UPDATE events SET payload_json = ? WHERE seq = ?")
                            .bind(encoded)
                            .bind(seq)
                            .execute(&mut *tx)
                            .await
                            .map_err(init_err)?;
                    }
                }
            }
            "session_updated" => {
                let is_cursor = val
                    .get("session")
                    .and_then(|s| s.get("provider"))
                    .and_then(Value::as_str)
                    == Some(CURSOR_PROVIDER);
                if is_cursor {
                    sqlx::query("DELETE FROM events WHERE seq = ?")
                        .bind(seq)
                        .execute(&mut *tx)
                        .await
                        .map_err(init_err)?;
                    continue;
                }
                let removed = val
                    .get_mut("session")
                    .and_then(|s| s.get_mut("agent_models"))
                    .and_then(Value::as_object_mut)
                    .is_some_and(|map| map.remove(CURSOR_PROVIDER).is_some());
                if removed && let Ok(encoded) = serde_json::to_string(&val) {
                    sqlx::query("UPDATE events SET payload_json = ? WHERE seq = ?")
                        .bind(encoded)
                        .bind(seq)
                        .execute(&mut *tx)
                        .await
                        .map_err(init_err)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

async fn scrub_cursor_meta(
    tx: &mut SqliteConnection,
    init_err: fn(sqlx::Error) -> StoreError,
) -> Result<(), StoreError> {
    for key in PROVIDER_MAP_META_KEYS {
        let Some(raw): Option<String> = sqlx::query_scalar("SELECT value FROM meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(init_err)?
        else {
            continue;
        };
        let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let removed = val
            .as_object_mut()
            .is_some_and(|map| map.remove(CURSOR_PROVIDER).is_some());
        if removed && let Ok(encoded) = serde_json::to_string(&val) {
            sqlx::query("UPDATE meta SET value = ? WHERE key = ?")
                .bind(encoded)
                .bind(key)
                .execute(&mut *tx)
                .await
                .map_err(init_err)?;
        }
    }
    if let Some(raw) = sqlx::query_scalar::<_, String>("SELECT value FROM meta WHERE key = ?")
        .bind("model_prefs")
        .fetch_optional(&mut *tx)
        .await
        .map_err(init_err)?
        && let Ok(mut val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = val.as_object_mut()
    {
        let mut changed = false;
        if obj.get("last_provider").and_then(Value::as_str) == Some(CURSOR_PROVIDER) {
            obj.remove("last_provider");
            changed = true;
        }
        if obj
            .get_mut("by_provider")
            .and_then(Value::as_object_mut)
            .is_some_and(|map| map.remove(CURSOR_PROVIDER).is_some())
        {
            changed = true;
        }
        if changed && let Ok(encoded) = serde_json::to_string(&val) {
            sqlx::query("UPDATE meta SET value = ? WHERE key = ?")
                .bind(encoded)
                .bind("model_prefs")
                .execute(&mut *tx)
                .await
                .map_err(init_err)?;
        }
    }
    Ok(())
}
