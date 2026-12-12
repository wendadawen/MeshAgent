//! 修复旧版已落盘的 Claude 上下文统计口径与错误码，不改动旧费用字段。

use sqlx::SqlitePool;

use super::codec::query_err;
use crate::storage::traits::StoreError;

const MIGRATION: &str = "telemetry_normalized_through_seq";

pub(super) async fn run(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let previous: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key = ?), 0)",
    )
    .bind(MIGRATION)
    .fetch_one(&mut *tx)
    .await
    .map_err(query_err)?;
    let latest: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM events")
        .fetch_one(&mut *tx)
        .await
        .map_err(query_err)?;
    if latest <= previous {
        return tx.commit().await.map_err(query_err);
    }

    // 旧 Claude 事件没有标明单次采样还是回合总量。保留原值以备排查，曲线不使用这些值。
    sqlx::query(
        "WITH observations AS MATERIALIZED (
            SELECT e.seq, e.session_id,
                json_extract(s.payload_json, '$.session.provider') AS provider,
                json_extract(s.payload_json, '$.session.external_id') AS thread
            FROM events e
            LEFT JOIN events s ON s.seq = (
                SELECT p.seq FROM events p
                WHERE p.session_id = e.session_id AND p.event_type = 'session_updated'
                  AND p.seq < e.seq
                ORDER BY p.seq DESC LIMIT 1
            )
            WHERE e.event_type = 'context_updated' AND e.seq > ?
              AND json_type(e.payload_json, '$.measured') IS NULL
        ), adjacent AS (
            SELECT seq, provider, thread,
                LAG(provider) OVER previous AS previous_provider,
                LAG(thread) OVER previous AS previous_thread
            FROM observations
            WINDOW previous AS (PARTITION BY session_id ORDER BY seq)
        )
        UPDATE events AS e SET payload_json = CASE
            WHEN adjacent.provider = 'claude'
                THEN json_set(e.payload_json, '$.measured', json('false'))
            ELSE json_set(e.payload_json, '$.reset', 'switch', '$.measured', json('true'))
        END
        FROM adjacent WHERE e.seq = adjacent.seq
          AND (adjacent.provider = 'claude'
            OR (adjacent.provider = adjacent.previous_provider
              AND adjacent.thread <> adjacent.previous_thread
              AND json_type(e.payload_json, '$.reset') IS NULL))",
    )
    .bind(previous)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "UPDATE sessions AS s SET context_used = NULL
         WHERE s.provider = 'claude' AND s.context_used IS NOT NULL AND (
            SELECT json_extract(e.payload_json, '$.measured')
            FROM events e WHERE e.session_id = s.id AND e.event_type = 'context_updated'
              AND json_type(e.payload_json, '$.reset') IS NULL
            ORDER BY seq DESC LIMIT 1
         ) = 0",
    )
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;

    sqlx::query(
        "UPDATE events SET payload_json = json_set(payload_json, '$.error.code', 'agent_connection')
         WHERE event_type = 'turn_finished' AND seq > ?
           AND json_extract(payload_json, '$.provider') = 'claude'
           AND json_extract(payload_json, '$.error.code') = 'turn_failed'
           AND lower(json_extract(payload_json, '$.error.detail')) LIKE 'api error:%stream error%'",
    )
    .bind(previous)
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    sqlx::query(
        "INSERT INTO meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(MIGRATION)
    .bind(latest.to_string())
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    tx.commit().await.map_err(query_err)
}

#[cfg(test)]
mod tests {
    use mesh_protocol::Event;

    use super::*;
    use crate::storage::{SqliteStore, Store};

    #[tokio::test]
    async fn marks_unknown_claude_context_and_preserves_legacy_cost_json() -> Result<(), StoreError>
    {
        let store = SqliteStore::open_in_memory().await?;
        let pool = &store.pool;
        sqlx::query("DELETE FROM meta WHERE key = ?")
            .bind(MIGRATION)
            .execute(pool)
            .await
            .map_err(query_err)?;
        let turn_payloads = [
            r#"{"type":"turn_finished","turn_id":"1","ok":true,"provider":"claude","usage":{"cost_usd_micros":635420}}"#,
            r#"{"type":"turn_finished","turn_id":"2","ok":true,"provider":"claude","usage":{"cost_usd_micros":708872}}"#,
            r#"{"type":"turn_finished","turn_id":"3","ok":false,"provider":"claude","usage":{"cost_usd_micros":725200}}"#,
            r#"{"type":"turn_finished","turn_id":"4","ok":true,"provider":"claude","usage":{"cost_usd_micros":100000}}"#,
            r#"{"type":"turn_finished","turn_id":"5","ok":true,"provider":"claude","usage":{"cost_usd_micros":165000}}"#,
        ];
        for (kind, payload) in [
            (
                "session_updated",
                r#"{"type":"session_updated","session":{"provider":"claude","external_id":"first"}}"#,
            ),
            (
                "context_updated",
                r#"{"type":"context_updated","used":663046,"limit":1000000}"#,
            ),
            ("turn_finished", turn_payloads[0]),
            ("turn_finished", turn_payloads[1]),
            ("turn_finished", turn_payloads[2]),
            (
                "session_updated",
                r#"{"type":"session_updated","session":{"provider":"claude","external_id":"second"}}"#,
            ),
            ("turn_finished", turn_payloads[3]),
        ] {
            sqlx::query("INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (1, 's1', ?, ?)")
                .bind(kind).bind(payload).execute(pool).await.map_err(query_err)?;
        }
        run(pool).await?;
        sqlx::query("INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (2, 's1', 'turn_finished', ?)")
            .bind(turn_payloads[4])
            .execute(pool).await.map_err(query_err)?;
        run(pool).await?;
        run(pool).await?;

        let stored_turn_payloads: Vec<String> = sqlx::query_scalar(
            "SELECT payload_json FROM events WHERE session_id = 's1' AND event_type = 'turn_finished' ORDER BY seq ASC",
        )
        .fetch_all(pool)
        .await
        .map_err(query_err)?;
        assert_eq!(stored_turn_payloads, turn_payloads);

        let events = store.list_session_telemetry_events("s1").await?;
        assert!(matches!(
            events[0].event,
            Event::ContextUpdated {
                used: 663_046,
                measured: Some(false),
                ..
            }
        ));
        let turn_ids: Vec<_> = events
            .iter()
            .filter_map(|env| match &env.event {
                Event::TurnFinished {
                    turn_id,
                    usage: Some(_),
                    ..
                } => Some(turn_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(turn_ids, vec!["1", "2", "3", "4", "5"]);
        Ok(())
    }
}
