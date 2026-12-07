//! 各厂商官方额度探测与本地 SQLite 统计汇总。

use std::collections::HashMap;

use mesh_protocol::{
    ErrorPayload, Event, ProviderKind, ProviderQuota, QuotaBucket, QuotaSource, QuotaWindow,
    TurnUsage,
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

    let (official_list, events_res, sessions_res) = tokio::join!(
        state.providers.probe_quotas(provider_filter),
        state.store.list_turn_events_since(since_7d),
        state.store.list_sessions(true, None),
    );
    let events = events_res.map_err(ErrorPayload::from)?;
    let session_providers: HashMap<String, ProviderKind> = sessions_res
        .map_err(ErrorPayload::from)?
        .into_iter()
        .map(|s| (s.id, s.provider))
        .collect();

    let mut acc_5h: HashMap<ProviderKind, BucketAcc> = HashMap::new();
    let mut acc_7d: HashMap<ProviderKind, BucketAcc> = HashMap::new();

    for env in events {
        if let Event::TurnFinished {
            provider, usage, ..
        } = env.event
        {
            let owner = env
                .session_id
                .as_deref()
                .and_then(|sid| session_providers.get(sid).copied());
            let Some(prov) = provider.or(owner) else {
                continue;
            };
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
