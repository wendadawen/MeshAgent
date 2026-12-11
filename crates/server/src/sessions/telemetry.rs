//! 会话全量统计与上下文变化曲线聚合（以 Hub SQLite 为唯一真值源，确保桌面端、移动端与网页端完全一致）。

use mesh_protocol::{
    ContextResetKind, ContextSample, Event, EventEnvelope, SessionStats, TurnUsage,
};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine, now_ms};
use crate::sessions::live::LiveSession;

const MAX_CONTEXT_SAMPLES: usize = 200;

pub(super) fn context_boundary(reset: ContextResetKind) -> Event {
    Event::ContextUpdated {
        used: 0,
        limit: 0,
        measured: Some(false),
        reset: Some(reset),
    }
}

/// 窗口规格、水位测量与边界各自独立；缺失水位时不产生数值采样。
pub(super) async fn on_context(
    engine: &Engine,
    live: &LiveSession,
    used: Option<u64>,
    limit: Option<u64>,
    reset: Option<ContextResetKind>,
) -> Result<(), SessionError> {
    let session = {
        let mut state = live.inner.lock().await;
        let next_used = used.or_else(|| {
            reset
                .is_none()
                .then_some(state.session.context_used)
                .flatten()
        });
        let next_limit = limit
            .filter(|&n| n > 0)
            .unwrap_or(state.session.context_limit);
        if reset.is_none()
            && state.session.context_used == next_used
            && state.session.context_limit == next_limit
        {
            return Ok(());
        }
        state.session.context_used = next_used;
        state.session.context_limit = next_limit;
        state.session.updated_at = now_ms();
        state.session.clone()
    };
    engine::persist(engine, &session).await?;
    if used.is_some() || reset.is_some() {
        engine::publish(
            engine,
            Some(&session.id),
            Event::ContextUpdated {
                used: used.unwrap_or_default(),
                limit: session.context_limit,
                measured: Some(used.is_some()),
                reset,
            },
        )
        .await?;
    }
    engine::publish_session(engine, &session).await
}

/// 费用计数器绑定原生线程，进程重拉、Hub 重启及切换 Agent 均沿用同一基线。
pub(super) async fn settle_cost(
    engine: &Engine,
    session_id: &str,
    external_id: Option<&str>,
    usage: &mut TurnUsage,
) -> Result<(), SessionError> {
    if let Some(counter) = usage.cost_counter_usd_micros
        && let Some(external_id) = external_id
    {
        let baseline = engine
            .store
            .last_cost_counter(session_id, external_id)
            .await
            .map_err(engine::map_store)?;
        usage.cost_usd_micros = Some(
            baseline
                .and_then(|previous| counter.checked_sub(previous))
                .unwrap_or(counter),
        );
    }
    Ok(())
}

/// 从最近一次清屏开始累计实际观测与明确的边界事件。
pub(crate) fn build_session_stats(events: &[EventEnvelope], page_last_seq: u64) -> SessionStats {
    let start = events
        .iter()
        .rposition(|env| matches!(env.event, Event::SessionCleared))
        .unwrap_or(0);
    let mut stats = SessionStats {
        as_of_seq: page_last_seq,
        ..SessionStats::default()
    };
    let mut peak = 0;
    let mut compactions: u32 = 0;

    for env in &events[start..] {
        stats.as_of_seq = stats.as_of_seq.max(env.seq);
        let (used, limit, measured, reset) = match &env.event {
            Event::TurnFinished { usage, .. } => {
                stats.turn_count = stats.turn_count.saturating_add(1);
                if let Some(usage) = usage {
                    stats.has_usage = true;
                    add_usage(&mut stats.total_usage, usage);
                }
                continue;
            }
            Event::SessionCleared => (0, 0, Some(false), Some(ContextResetKind::Clear)),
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
            &mut stats.context_history,
            ContextSample {
                seq: env.seq,
                ts: env.ts,
                used,
                limit,
                reset,
                measured,
            },
        );
    }

    stats.context_peak = Some(peak);
    stats.context_compactions = Some(compactions);
    stats
}

fn add_usage(total: &mut TurnUsage, usage: &TurnUsage) {
    total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
    total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
    total.cache_read_tokens = total
        .cache_read_tokens
        .saturating_add(usage.cache_read_tokens);
    total.cache_creation_tokens = total
        .cache_creation_tokens
        .saturating_add(usage.cache_creation_tokens);
    if let Some(cost) = usage.cost_usd_micros {
        total.cost_usd_micros = Some(total.cost_usd_micros.unwrap_or(0).saturating_add(cost));
    }
}

/// 达到上限时移除最早的普通点。优先保留首尾、边界及其前后水位。
/// 与 Link 实时追加规则一致，重新加载和持续观看得到同样的采样集合。
fn push_sample(history: &mut Vec<ContextSample>, point: ContextSample) {
    if let Some(prev) = history.last()
        && prev.reset.is_none()
        && point.reset.is_none()
        && prev.used == point.used
        && prev.limit == point.limit
    {
        return;
    }
    history.push(point);
    if history.len() > MAX_CONTEXT_SAMPLES {
        let index = history
            .windows(3)
            .position(|window| window.iter().all(|point| point.reset.is_none()));
        history.remove(index.map_or(0, |index| index + 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(seq: u64, event: Event) -> EventEnvelope {
        EventEnvelope {
            seq,
            ts: 1_700_000_000_000 + (seq as i64) * 1000,
            session_id: Some("s1".into()),
            event,
        }
    }

    fn turn_done(seq: u64, input: u64, output: u64) -> EventEnvelope {
        env(
            seq,
            Event::TurnFinished {
                turn_id: format!("t{seq}"),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 100,
                wait_ms: 0,
                model: Some("gemini-4-neon".into()),
                provider: None,
                external_id: None,
                usage: Some(TurnUsage {
                    input_tokens: input,
                    output_tokens: output,
                    total_tokens: input + output,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    cost_usd_micros: None,
                    cost_counter_usd_micros: None,
                }),
            },
        )
    }

    #[test]
    fn aggregates_full_turns_usage_and_compaction_cliffs_after_last_clear() {
        let events = vec![
            turn_done(1, 50_000, 1_000),
            env(2, Event::SessionCleared),
            env(
                3,
                Event::ContextUpdated {
                    used: 120_000,
                    limit: 1_048_576,
                    measured: Some(true),
                    reset: None,
                },
            ),
            turn_done(4, 100_000, 2_000),
            env(
                5,
                Event::ContextUpdated {
                    used: 520_000,
                    limit: 1_048_576,
                    measured: Some(true),
                    reset: None,
                },
            ),
            env(
                6,
                Event::ContextUpdated {
                    used: 28_000,
                    limit: 1_048_576,
                    measured: Some(true),
                    reset: Some(ContextResetKind::Compact),
                },
            ),
            turn_done(7, 40_000, 3_000),
        ];

        let stats = build_session_stats(&events, 9);
        assert_eq!(stats.as_of_seq, 9);
        assert_eq!(stats.turn_count, 2);
        assert!(stats.has_usage);
        assert_eq!(stats.total_usage.input_tokens, 140_000);
        assert_eq!(stats.total_usage.output_tokens, 5_000);
        assert_eq!(stats.context_history.len(), 4);
        assert_eq!(
            stats.context_history[0].reset,
            Some(ContextResetKind::Clear)
        );
        assert_eq!(
            stats.context_history[3].reset,
            Some(ContextResetKind::Compact)
        );
        assert_eq!(stats.context_peak, Some(520_000));
        assert_eq!(stats.context_compactions, Some(1));
    }

    #[test]
    fn large_drops_without_confirmation_and_unmeasured_events_do_not_inflate_statistics() {
        let measured = |used| Event::ContextUpdated {
            used,
            limit: 1_000_000,
            measured: Some(true),
            reset: None,
        };
        let stats = build_session_stats(
            &[
                env(1, measured(70_000)),
                env(
                    2,
                    Event::ContextUpdated {
                        used: 663_046,
                        limit: 1_000_000,
                        measured: Some(false),
                        reset: None,
                    },
                ),
                env(3, context_boundary(ContextResetKind::Switch)),
                env(4, measured(40_000)),
                env(5, measured(10_000)),
            ],
            5,
        );
        assert_eq!(stats.context_peak, Some(70_000));
        assert_eq!(stats.context_compactions, Some(0));
        assert_eq!(
            stats
                .context_history
                .iter()
                .map(|p| p.seq)
                .collect::<Vec<_>>(),
            vec![1, 3, 4, 5]
        );
    }

    #[test]
    fn downsampling_always_preserves_compaction_peak_and_drop() {
        let mut events = Vec::new();
        for seq in 1..=260u64 {
            let used = if seq == 150 {
                520_000
            } else if seq == 151 {
                28_000
            } else {
                seq * 1_000
            };
            events.push(env(
                seq,
                Event::ContextUpdated {
                    used,
                    limit: 1_048_576,
                    measured: Some(true),
                    reset: (seq == 151).then_some(ContextResetKind::Compact),
                },
            ));
        }
        let stats = build_session_stats(&events, 260);
        assert!(stats.context_history.len() <= MAX_CONTEXT_SAMPLES);
        assert!(stats.context_history.iter().any(|p| p.used == 520_000));
        assert!(
            stats
                .context_history
                .iter()
                .any(|p| p.used == 28_000 && p.reset == Some(ContextResetKind::Compact))
        );
    }
}
