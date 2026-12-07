//! 会话全量统计与上下文变化曲线聚合（以 Hub SQLite 为唯一真值源，确保桌面端、移动端与网页端完全一致）。

use mesh_protocol::{
    ContextResetKind, ContextSample, Event, EventEnvelope, SessionStats, TurnUsage,
};

/// 触发上下文压缩回落标记的下降比例阈值（低于前值的 85% 视为压缩回落）。
const COMPACT_DROP_NUM: u64 = 85;
const COMPACT_DROP_DEN: u64 = 100;
/// 下发给前端的最大上下文曲线采样点数（超限时保真保留首尾、全部回落拐点及压缩前峰值）。
const MAX_CONTEXT_SAMPLES: usize = 200;

/// 从单个会话的轻量遥测事件流（按 `seq` 升序）构建权威 `SessionStats`。
///
/// 仅聚合自最近一次 `SessionCleared` 起的有效上下文周期；`as_of_seq` 取本批事件与已下发页的最大序号，
/// 供前端作为增量叠加实时事件的严格去重基线。
pub(crate) fn build_session_stats(events: &[EventEnvelope], page_last_seq: u64) -> SessionStats {
    let start_idx = events
        .iter()
        .rposition(|env| matches!(env.event, Event::SessionCleared))
        .unwrap_or(0);
    let active = &events[start_idx..];

    let mut turn_count: u32 = 0;
    let mut total_usage = TurnUsage::default();
    let mut has_usage = false;
    let mut history: Vec<ContextSample> = Vec::new();
    let mut as_of_seq = page_last_seq;

    for env in active {
        if env.seq > as_of_seq {
            as_of_seq = env.seq;
        }
        match &env.event {
            Event::SessionCleared => {
                turn_count = 0;
                total_usage = TurnUsage::default();
                has_usage = false;
                history.clear();
                history.push(ContextSample {
                    seq: env.seq,
                    ts: env.ts,
                    used: 0,
                    limit: 0,
                    reset: Some(ContextResetKind::Clear),
                });
            }
            Event::TurnFinished { usage, .. } => {
                turn_count = turn_count.saturating_add(1);
                if let Some(u) = usage {
                    has_usage = true;
                    total_usage.input_tokens =
                        total_usage.input_tokens.saturating_add(u.input_tokens);
                    total_usage.output_tokens =
                        total_usage.output_tokens.saturating_add(u.output_tokens);
                    total_usage.total_tokens =
                        total_usage.total_tokens.saturating_add(u.total_tokens);
                    total_usage.cache_read_tokens = total_usage
                        .cache_read_tokens
                        .saturating_add(u.cache_read_tokens);
                    total_usage.cache_creation_tokens = total_usage
                        .cache_creation_tokens
                        .saturating_add(u.cache_creation_tokens);
                    if let Some(cost) = u.cost_usd_micros {
                        total_usage.cost_usd_micros = Some(
                            total_usage
                                .cost_usd_micros
                                .unwrap_or(0)
                                .saturating_add(cost),
                        );
                    }
                }
            }
            Event::ContextUpdated { used, limit } => {
                push_sample(&mut history, env.seq, env.ts, *used, *limit, None);
            }
            Event::AgentSwitched { .. } if history.last().is_some_and(|p| p.used > 0) => {
                push_sample(
                    &mut history,
                    env.seq,
                    env.ts,
                    0,
                    0,
                    Some(ContextResetKind::Switch),
                );
            }
            _ => {}
        }
    }

    SessionStats {
        as_of_seq,
        turn_count,
        total_usage,
        has_usage,
        context_history: downsample_preserving_cliffs(history, MAX_CONTEXT_SAMPLES),
    }
}

fn push_sample(
    history: &mut Vec<ContextSample>,
    seq: u64,
    ts: i64,
    used: u64,
    limit: u64,
    explicit_reset: Option<ContextResetKind>,
) {
    if let Some(prev) = history.last()
        && explicit_reset.is_none()
        && prev.used == used
        && prev.limit == limit
    {
        return;
    }
    let reset = explicit_reset.or_else(|| {
        let prev = history.last()?;
        if prev.reset.is_none()
            && prev.used > 0
            && used.saturating_mul(COMPACT_DROP_DEN) < prev.used.saturating_mul(COMPACT_DROP_NUM)
        {
            Some(ContextResetKind::Compact)
        } else {
            None
        }
    });
    history.push(ContextSample {
        seq,
        ts,
        used,
        limit,
        reset,
    });
}

/// 超过上限时做保真降采样：始终保留首点、末点、所有压缩/重置点及其前一个峰值点，避免压缩悬崖被抹平。
fn downsample_preserving_cliffs(
    points: Vec<ContextSample>,
    max_points: usize,
) -> Vec<ContextSample> {
    let n = points.len();
    if n <= max_points || max_points < 2 {
        return points;
    }
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[n - 1] = true;
    for (idx, pt) in points.iter().enumerate() {
        if pt.reset.is_some() {
            keep[idx] = true;
            if idx > 0 {
                keep[idx - 1] = true;
            }
        }
    }
    let kept_count = keep.iter().filter(|&&v| v).count();
    if kept_count < max_points {
        let remain = max_points - kept_count;
        let step = (n as f64) / (remain as f64);
        for slot in 0..remain {
            let idx = ((slot as f64) * step).floor() as usize;
            if idx < n {
                keep[idx] = true;
            }
        }
    }
    let mut out: Vec<ContextSample> = points
        .into_iter()
        .enumerate()
        .filter_map(|(idx, pt)| keep[idx].then_some(pt))
        .collect();
    if out.len() > max_points {
        // 极端情况下（压缩拐点自身超限）始终保住首点与最新末点，裁剪中间最旧拐点。
        let drop_count = out.len() - max_points;
        out.drain(1..=drop_count);
    }
    out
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
                usage: Some(TurnUsage {
                    input_tokens: input,
                    output_tokens: output,
                    total_tokens: input + output,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    cost_usd_micros: None,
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
                },
            ),
            turn_done(4, 100_000, 2_000),
            env(
                5,
                Event::ContextUpdated {
                    used: 520_000,
                    limit: 1_048_576,
                },
            ),
            env(
                6,
                Event::ContextUpdated {
                    used: 28_000,
                    limit: 1_048_576,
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
