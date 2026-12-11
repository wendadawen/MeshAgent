//! 修复旧版已落盘的 Claude 统计口径，保留原始费用计数器。

use sqlx::SqlitePool;

use super::codec::query_err;
use crate::storage::traits::StoreError;

const MIGRATION: &str = "context_and_claude_cost_v1";

pub(super) async fn run(pool: &SqlitePool) -> Result<(), StoreError> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(query_err)?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM meta WHERE key = ?)")
        .bind(MIGRATION)
        .fetch_one(&mut *tx)
        .await
        .map_err(query_err)?;
    if exists {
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
            WHERE e.event_type = 'context_updated'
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
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    sqlx::query("UPDATE sessions SET context_used = NULL WHERE provider = 'claude'")
        .execute(&mut *tx)
        .await
        .map_err(query_err)?;

    // 只在同一个原生线程内做差。无法确认归属的旧记录保留计数器，单轮费用保持未知。
    sqlx::query(
        "WITH counters AS MATERIALIZED (
            SELECT e.seq, e.session_id,
                json_extract(e.payload_json, '$.usage.cost_usd_micros') AS counter,
                (SELECT json_extract(s.payload_json, '$.session.external_id')
                 FROM events s
                 WHERE s.session_id = e.session_id AND s.event_type = 'session_updated'
                   AND s.seq < e.seq
                   AND json_extract(s.payload_json, '$.session.provider') = 'claude'
                   AND json_type(s.payload_json, '$.session.external_id') = 'text'
                 ORDER BY s.seq DESC LIMIT 1) AS thread
            FROM events e
            WHERE e.event_type = 'turn_finished'
              AND json_extract(e.payload_json, '$.provider') = 'claude'
              AND json_type(e.payload_json, '$.usage.cost_usd_micros') = 'integer'
              AND json_type(e.payload_json, '$.usage.cost_counter_usd_micros') IS NULL
        ), deltas AS (
            SELECT seq, counter, thread,
                LAG(counter, 1, 0) OVER (PARTITION BY session_id, thread ORDER BY seq) AS baseline
            FROM counters
        )
        UPDATE events AS e SET payload_json = json_set(e.payload_json,
            '$.usage.cost_counter_usd_micros', deltas.counter,
            '$.usage.cost_usd_micros', CASE
                WHEN deltas.thread IS NULL THEN NULL
                WHEN deltas.counter < deltas.baseline THEN deltas.counter
                ELSE deltas.counter - deltas.baseline END,
            '$.external_id', deltas.thread)
        FROM deltas WHERE e.seq = deltas.seq",
    )
    .execute(&mut *tx)
    .await
    .map_err(query_err)?;
    sqlx::query("INSERT INTO meta (key, value) VALUES (?, '1')")
        .bind(MIGRATION)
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
    async fn repairs_legacy_claude_turn_costs_and_marks_unknown_context() -> Result<(), StoreError>
    {
        let store = SqliteStore::open_in_memory().await?;
        let pool = &store.pool;
        sqlx::query("DELETE FROM meta WHERE key = ?")
            .bind(MIGRATION)
            .execute(pool)
            .await
            .map_err(query_err)?;
        for (kind, payload) in [
            (
                "session_updated",
                r#"{"type":"session_updated","session":{"provider":"claude","external_id":"first"}}"#,
            ),
            (
                "context_updated",
                r#"{"type":"context_updated","used":663046,"limit":1000000}"#,
            ),
            (
                "turn_finished",
                r#"{"type":"turn_finished","turn_id":"1","ok":true,"provider":"claude","usage":{"cost_usd_micros":635420}}"#,
            ),
            (
                "turn_finished",
                r#"{"type":"turn_finished","turn_id":"2","ok":true,"provider":"claude","usage":{"cost_usd_micros":708872}}"#,
            ),
            (
                "turn_finished",
                r#"{"type":"turn_finished","turn_id":"3","ok":false,"provider":"claude","usage":{"cost_usd_micros":725200}}"#,
            ),
            (
                "session_updated",
                r#"{"type":"session_updated","session":{"provider":"claude","external_id":"second"}}"#,
            ),
            (
                "turn_finished",
                r#"{"type":"turn_finished","turn_id":"4","ok":true,"provider":"claude","usage":{"cost_usd_micros":100000}}"#,
            ),
        ] {
            sqlx::query("INSERT INTO events (ts, session_id, event_type, payload_json) VALUES (1, 's1', ?, ?)")
                .bind(kind).bind(payload).execute(pool).await.map_err(query_err)?;
        }
        run(pool).await?;
        run(pool).await?;
        assert_eq!(store.last_cost_counter("s1", "first").await?, Some(725_200));
        assert_eq!(
            store.last_cost_counter("s1", "second").await?,
            Some(100_000)
        );
        let events = store.list_session_telemetry_events("s1").await?;
        assert!(matches!(
            events[0].event,
            Event::ContextUpdated {
                used: 663_046,
                measured: Some(false),
                ..
            }
        ));
        let costs: Vec<_> = events
            .iter()
            .filter_map(|env| match &env.event {
                Event::TurnFinished {
                    usage: Some(usage), ..
                } => usage.cost_usd_micros,
                _ => None,
            })
            .collect();
        assert_eq!(costs, vec![635_420, 73_452, 16_328, 100_000]);
        Ok(())
    }
}
