//! 各厂商本机用量与额度汇总（结合本地 SQLite 统计与驱动官方额度探测）。

use std::collections::HashMap;

use mesh_protocol::{
    ErrorPayload, Event, ProviderKind, ProviderQuota, QuotaBucket, QuotaSource, TurnUsage,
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
        }
    }
}

/// 汇总各厂商近 5 小时 / 近 7 天真实本地用量统计（后续由各驱动官方额度探测叠加在顶部）。
pub(crate) async fn probe_quotas(
    state: &AppState,
    provider_filter: Option<ProviderKind>,
) -> Result<Vec<ProviderQuota>, ErrorPayload> {
    let now = chrono::Utc::now().timestamp_millis();
    let since_7d = now.saturating_sub(SEVEN_DAYS_MS);
    let since_5h = now.saturating_sub(FIVE_HOURS_MS);

    let events = state
        .store
        .list_turn_events_since(since_7d)
        .await
        .map_err(ErrorPayload::from)?;
    let session_providers: HashMap<String, ProviderKind> = state
        .store
        .list_sessions(true, None)
        .await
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

    let providers: Vec<ProviderKind> = match provider_filter {
        Some(kind) => vec![kind],
        None => state.providers.registered_kinds(),
    };
    let mut out = Vec::with_capacity(providers.len());
    for kind in providers {
        let b5 = build_local_bucket("近 5 小时", acc_5h.get(&kind));
        let b7 = build_local_bucket("近 7 天", acc_7d.get(&kind));
        out.push(ProviderQuota {
            provider: kind,
            logged_in: true,
            plan_label: None,
            buckets: vec![b5, b7],
        });
    }
    Ok(out)
}

fn build_local_bucket(label: &str, acc: Option<&BucketAcc>) -> QuotaBucket {
    QuotaBucket {
        label: label.to_owned(),
        source: QuotaSource::LocalStats,
        remaining_percent: None,
        resets_at: None,
        detail: None,
        input_tokens: acc.map_or(0, |v| v.input_tokens),
        output_tokens: acc.map_or(0, |v| v.output_tokens),
        cache_read_tokens: acc.map_or(0, |v| v.cache_read_tokens),
        cache_creation_tokens: acc.map_or(0, |v| v.cache_creation_tokens),
        has_token_usage: acc.is_some_and(|v| v.has_token_usage),
        turns: acc.map_or(0, |v| v.turns),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_tracks_cache_tokens_and_distinguishes_missing_usage() {
        let mut without = BucketAcc::default();
        without.record(None);
        let b0 = build_local_bucket("近 5 小时", Some(&without));
        assert_eq!(b0.turns, 1);
        assert!(!b0.has_token_usage);

        let mut with = BucketAcc::default();
        with.record(Some(&TurnUsage {
            input_tokens: 1000,
            output_tokens: 200,
            total_tokens: 1200,
            cache_read_tokens: 800,
            cache_creation_tokens: 50,
        }));
        let b1 = build_local_bucket("近 5 小时", Some(&with));
        assert!(b1.has_token_usage);
        assert_eq!(b1.cache_read_tokens, 800);
        assert_eq!(b1.cache_creation_tokens, 50);
    }
}
