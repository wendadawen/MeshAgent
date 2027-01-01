//! 会话统计与事件同事务更新。统计草稿和历史回放共用同一聚合函数。
use super::{
    SqliteStore, StoreError,
    codec::{codec_err, query_err},
};
use mesh_protocol::{
    ContextResetKind, ContextSample, Event, EventEnvelope, SessionStats, TurnUsage,
};
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::VecDeque;

pub(crate) const MAX_CONTEXT_SAMPLES: usize = 200;

pub(super) async fn ensure_table(pool: &SqlitePool) -> Result<(), StoreError> {
    sqlx::query("CREATE TABLE IF NOT EXISTS session_stats(session_id TEXT PRIMARY KEY, snapshot TEXT NOT NULL)")
        .execute(pool).await.map_err(query_err)?;
    sqlx::query("CREATE TRIGGER IF NOT EXISTS del_session_stats AFTER DELETE ON sessions BEGIN DELETE FROM session_stats WHERE session_id=OLD.id; END")
        .execute(pool).await.map_err(query_err)?;
    Ok(())
}

async fn read(conn: &mut SqliteConnection, id: &str) -> Result<Option<SessionStats>, StoreError> {
    let json: Option<String> =
        sqlx::query_scalar("SELECT snapshot FROM session_stats WHERE session_id=?")
            .bind(id)
            .fetch_optional(conn)
            .await
            .map_err(query_err)?;
    json.map(|s| serde_json::from_str(&s).map_err(codec_err))
        .transpose()
}

impl SqliteStore {
    pub(crate) async fn session_stats(&self, id: &str) -> Result<Option<SessionStats>, StoreError> {
        let mut conn = self.pool.acquire().await.map_err(query_err)?;
        read(&mut conn, id).await
    }
}

pub(super) fn counted(event: &Event) -> bool {
    matches!(
        event,
        Event::ContextUpdated { .. } | Event::TurnFinished { .. } | Event::AgentSwitched { .. }
    )
}

pub(super) async fn save(
    conn: &mut SqliteConnection,
    id: &str,
    stats: &SessionStats,
) -> Result<(), StoreError> {
    sqlx::query("INSERT INTO session_stats(session_id,snapshot) VALUES(?,?) ON CONFLICT(session_id) DO UPDATE SET snapshot=excluded.snapshot")
        .bind(id).bind(serde_json::to_string(stats).map_err(codec_err)?).execute(conn).await.map_err(query_err)?;
    Ok(())
}

pub(super) async fn update(
    conn: &mut SqliteConnection,
    env: &EventEnvelope,
) -> Result<(), StoreError> {
    if let Some(sid) = env.session_id.as_deref()
        && counted(&env.event)
    {
        let mut stats = read(conn, sid).await?.unwrap_or_default();
        extend_session_stats(&mut stats, std::slice::from_ref(env));
        save(conn, sid, &stats).await?;
    }
    Ok(())
}

/// 累计实际观测与明确的边界事件。重叠的首页、回放和重复调用均按严格递增的序号去重。
pub(crate) fn extend_session_stats(stats: &mut SessionStats, events: &[EventEnvelope]) {
    let mut peak = stats.context_peak.unwrap_or_default();
    let mut compactions = stats.context_compactions.unwrap_or_default();
    let mut history = VecDeque::from(std::mem::take(&mut stats.context_history));
    for env in events {
        if env.seq <= stats.as_of_seq {
            continue;
        }
        stats.as_of_seq = env.seq;
        let (used, limit, measured, reset) = match &env.event {
            Event::TurnFinished { usage, .. } => {
                stats.turn_count = stats.turn_count.saturating_add(1);
                if let Some(usage) = usage {
                    stats.has_usage = true;
                    add_usage(&mut stats.total_usage, usage);
                }
                continue;
            }
            Event::AgentSwitched { .. } => (0, 0, Some(false), Some(ContextResetKind::Switch)),
            Event::ContextUpdated {
                used,
                limit,
                measured,
                reset,
            } if *measured != Some(false) || reset.is_some() => (*used, *limit, *measured, *reset),
            _ => continue,
        };
        if measured != Some(false) {
            peak = peak.max(used);
        }
        if reset == Some(ContextResetKind::Compact) {
            compactions = compactions.saturating_add(1);
        }
        push_sample(
            &mut history,
            ContextSample {
                seq: env.seq,
                ts: env.ts,
                used,
                limit,
                reset,
                measured,
            },
            peak,
        );
    }

    stats.context_history = history.into();
    stats.context_peak = Some(peak);
    stats.context_compactions = Some(compactions);
}

fn add_usage(total: &mut TurnUsage, usage: &TurnUsage) {
    total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
    // 驱动上报矛盾统计（如 total_tokens < input_tokens）时按 input+output 下界校正，避免污染累计总数。
    let normalized_total = usage
        .total_tokens
        .max(usage.input_tokens.saturating_add(usage.output_tokens));
    total.total_tokens = total.total_tokens.saturating_add(normalized_total);
    total.cache_read_tokens = total
        .cache_read_tokens
        .saturating_add(usage.cache_read_tokens);
    total.cache_creation_tokens = total
        .cache_creation_tokens
        .saturating_add(usage.cache_creation_tokens);
}

/// 达到上限时优先淘汰最旧的普通采样点，保留压缩边界（`Compact`）与历史峰值点。
fn push_sample(history: &mut VecDeque<ContextSample>, point: ContextSample, peak: u64) {
    if let Some(prev) = history.back()
        && prev.reset.is_none()
        && point.reset.is_none()
        && prev.used == point.used
        && prev.limit == point.limit
    {
        return;
    }
    history.push_back(point);
    if history.len() > MAX_CONTEXT_SAMPLES {
        let drop_idx = history
            .iter()
            .position(|p| {
                p.reset != Some(ContextResetKind::Compact)
                    && !(p.measured != Some(false) && peak > 0 && p.used == peak)
            })
            .unwrap_or(0);
        let _ = history.remove(drop_idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::test_support;
    #[tokio::test]
    async fn persisted_stats_follow_committed_events_only() -> Result<(), Box<dyn std::error::Error>>
    {
        let store = SqliteStore::open_in_memory().await?;
        let session = test_support::sample_session("stats", "统计", "", 2, false);
        let rows = store
            .save_session_events(
                &session,
                vec![
                    test_support::turn_finished_event("t", None),
                    Event::ContextUpdated {
                        used: 7,
                        limit: 20,
                        measured: Some(true),
                        reset: None,
                    },
                ],
            )
            .await?;
        let raw: String =
            sqlx::query_scalar("SELECT snapshot FROM session_stats WHERE session_id='stats'")
                .fetch_one(&store.pool)
                .await?;
        let stats: mesh_protocol::SessionStats = serde_json::from_str(&raw)?;
        assert_eq!(stats.turn_count, 1);
        assert_eq!(stats.context_peak, Some(7));
        assert_eq!(stats.as_of_seq, rows[1].seq);
        sqlx::query("CREATE TRIGGER reject_event BEFORE INSERT ON events WHEN new.event_type='text_delta' BEGIN SELECT RAISE(ABORT,'stop'); END").execute(&store.pool).await?;
        assert!(
            store
                .save_session_events(
                    &session,
                    vec![
                        test_support::turn_finished_event("t2", None),
                        Event::TextDelta {
                            text: "拒绝".into()
                        }
                    ]
                )
                .await
                .is_err()
        );
        assert_eq!(
            raw,
            sqlx::query_scalar::<_, String>(
                "SELECT snapshot FROM session_stats WHERE session_id='stats'"
            )
            .fetch_one(&store.pool)
            .await?
        );
        Ok(())
    }
}
