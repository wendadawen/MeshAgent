//! 各厂商官方额度探测与本地 SQLite 统计汇总。

use std::collections::HashMap;

use mesh_protocol::{
    ErrorPayload, Event, ProviderKind, ProviderQuota, QuotaBucket, QuotaSource, QuotaWindow,
    SessionUsageRank, TurnUsage,
};

use crate::gateway::AppState;

const FIVE_HOURS_MS: i64 = 5 * 60 * 60 * 1000;
const SEVEN_DAYS_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Default)]
struct BucketAcc {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    cost_usd_micros: u64,
    has_token_usage: bool,
    turns: u32,
}

impl BucketAcc {
    fn record(&mut self, usage: Option<&TurnUsage>) {
        self.turns = self.turns.saturating_add(1);
        if let Some(u) = usage {
            self.has_token_usage = true;
            self.input_tokens = self.input_tokens.saturating_add(u.input_tokens);
            self.output_tokens = self.output_tokens.saturating_add(u.output_tokens);
            self.cache_read_tokens = self.cache_read_tokens.saturating_add(u.cache_read_tokens);
            self.cache_creation_tokens = self
                .cache_creation_tokens
                .saturating_add(u.cache_creation_tokens);
            if let Some(cost) = u.cost_usd_micros {
                self.cost_usd_micros = self.cost_usd_micros.saturating_add(cost);
            }
        }
    }
}

/// 并发汇总各厂商官方额度快照（由各自 `quota.rs` 独立探测）与 Hub 本地近 5 小时 / 近 7 天真实统计。
pub(crate) async fn probe_quotas(
    state: &AppState,
    provider_filter: Option<ProviderKind>,
) -> Result<Vec<ProviderQuota>, ErrorPayload> {
    let now = chrono::Utc::now().timestamp_millis();
    let since_7d = now.saturating_sub(SEVEN_DAYS_MS);
    let since_5h = now.saturating_sub(FIVE_HOURS_MS);

    let (official_list, events_res) = tokio::join!(
        state.providers.probe_quotas(provider_filter),
        state.store.list_turn_events_since(since_7d),
    );
    let events = events_res.map_err(ErrorPayload::from)?;

    let mut acc_5h: HashMap<ProviderKind, BucketAcc> = HashMap::new();
    let mut acc_7d: HashMap<ProviderKind, BucketAcc> = HashMap::new();

    for env in events {
        if let Event::TurnFinished {
            provider: Some(prov),
            usage,
            ..
        } = env.event
        {
            acc_7d.entry(prov).or_default().record(usage.as_ref());
            if env.ts >= since_5h {
                acc_5h.entry(prov).or_default().record(usage.as_ref());
            }
        }
    }

    let mut out = Vec::with_capacity(official_list.len());
    for (kind, snap) in official_list {
        let mut buckets = snap.buckets;
        buckets.push(build_local_bucket(QuotaWindow::Hours5, acc_5h.get(&kind)));
        buckets.push(build_local_bucket(QuotaWindow::Days7, acc_7d.get(&kind)));
        out.push(ProviderQuota {
            provider: kind,
            logged_in: snap.logged_in,
            plan_label: snap.plan_label,
            buckets,
        });
    }
    Ok(out)
}

/// 按会话聚合近 N 天花费与 Token 排行（用于「设置 → 用量」页会话排行表）。
pub(crate) async fn session_usage_ranking(
    state: &AppState,
    limit: Option<u32>,
    days: Option<u32>,
) -> Result<Vec<SessionUsageRank>, ErrorPayload> {
    let window_days = i64::from(days.unwrap_or(7).clamp(1, 90));
    let since = chrono::Utc::now()
        .timestamp_millis()
        .saturating_sub(window_days * 24 * 60 * 60 * 1000);
    let max_items = limit.unwrap_or(20).clamp(1, 100) as usize;

    let (events_res, sessions_res) = tokio::join!(
        state.store.list_turn_events_since(since),
        state.store.list_sessions(true, None),
    );
    let events = events_res.map_err(ErrorPayload::from)?;
    let sessions = sessions_res.map_err(ErrorPayload::from)?;
    let session_map: HashMap<String, _> = sessions.into_iter().map(|s| (s.id.clone(), s)).collect();

    let mut per_session: HashMap<String, BucketAcc> = HashMap::new();
    for env in events {
        let Some(sid) = env.session_id else {
            continue;
        };
        if let Event::TurnFinished { usage, .. } = env.event {
            per_session.entry(sid).or_default().record(usage.as_ref());
        }
    }

    let mut ranks: Vec<SessionUsageRank> = per_session
        .into_iter()
        .filter_map(|(sid, acc)| {
            let s = session_map.get(&sid)?;
            // 仅统计未归档顶层/子会话，避免点击隐藏旁路或已归档会话造成界面语义错乱。
            if s.archived || s.side_of.is_some() {
                return None;
            }
            Some(SessionUsageRank {
                session_id: sid,
                title: s.title.clone(),
                provider: s.provider,
                model: s.model.clone(),
                input_tokens: acc.input_tokens,
                output_tokens: acc.output_tokens,
                cache_read_tokens: acc.cache_read_tokens,
                turns: acc.turns,
                cost_usd_micros: acc.cost_usd_micros,
            })
        })
        .collect();
    ranks.sort_by(|a, b| {
        b.cost_usd_micros
            .cmp(&a.cost_usd_micros)
            .then_with(|| {
                b.input_tokens
                    .saturating_add(b.output_tokens)
                    .cmp(&a.input_tokens.saturating_add(a.output_tokens))
            })
            .then_with(|| b.turns.cmp(&a.turns))
    });
    ranks.truncate(max_items);
    Ok(ranks)
}

fn build_local_bucket(window: QuotaWindow, acc: Option<&BucketAcc>) -> QuotaBucket {
    QuotaBucket {
        label: String::new(),
        source: QuotaSource::LocalStats,
        window: Some(window),
        remaining_percent: None,
        resets_at: None,
        detail: None,
        input_tokens: acc.map_or(0, |v| v.input_tokens),
        output_tokens: acc.map_or(0, |v| v.output_tokens),
        cache_read_tokens: acc.map_or(0, |v| v.cache_read_tokens),
        cache_creation_tokens: acc.map_or(0, |v| v.cache_creation_tokens),
        has_token_usage: acc.is_some_and(|v| v.has_token_usage),
        turns: acc.map_or(0, |v| v.turns),
        cost_usd_micros: acc.map_or(0, |v| v.cost_usd_micros),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_tracks_cache_tokens_cost_and_distinguishes_missing_usage() {
        let mut without = BucketAcc::default();
        without.record(None);
        let b0 = build_local_bucket(QuotaWindow::Hours5, Some(&without));
        assert_eq!(b0.turns, 1);
        assert!(!b0.has_token_usage);
        assert_eq!(b0.cost_usd_micros, 0);

        let mut with = BucketAcc::default();
        with.record(Some(&TurnUsage {
            input_tokens: 1000,
            output_tokens: 200,
            total_tokens: 1200,
            cache_read_tokens: 800,
            cache_creation_tokens: 50,
            cost_usd_micros: Some(12_500),
        }));
        let b1 = build_local_bucket(QuotaWindow::Hours5, Some(&with));
        assert!(b1.has_token_usage);
        assert_eq!(b1.cache_read_tokens, 800);
        assert_eq!(b1.cache_creation_tokens, 50);
        assert_eq!(b1.cost_usd_micros, 12_500);
    }
}
