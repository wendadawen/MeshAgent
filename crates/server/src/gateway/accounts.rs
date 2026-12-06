//! 账号隔离管理、多桶额度统计与出口代理探测。

use std::collections::HashMap;

use mesh_protocol::{
    AccountProfile, AccountQuota, ErrorCode, ErrorPayload, Event, ProviderKind, QuotaBucket,
    QuotaSource, Reply,
};
use mesh_providers::{
    EgressPolicy, check_account_logged_in, default_account_id, is_default_account_id,
};
use uuid::Uuid;

use crate::gateway::AppState;

const FIVE_HOURS_MS: i64 = 5 * 60 * 60 * 1000;
const SEVEN_DAYS_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const LABEL_MAX_CHARS: usize = 32;

pub(crate) async fn list_accounts(state: &AppState) -> Result<Vec<AccountProfile>, ErrorPayload> {
    state.store.list_accounts().await.map_err(Into::into)
}

pub(crate) async fn save_account(
    state: &AppState,
    mut profile: AccountProfile,
    api_key: Option<String>,
) -> Result<AccountProfile, ErrorPayload> {
    let label = profile.label.trim().to_owned();
    if label.is_empty() || label.chars().count() > LABEL_MAX_CHARS {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("账号名称需为 1–{LABEL_MAX_CHARS} 个字符"),
        ));
    }
    profile.label = label;

    let id = profile.id.trim().to_owned();
    profile.id = if id.is_empty() {
        Uuid::new_v4().to_string()
    } else {
        id
    };

    profile.api_base_url = profile
        .api_base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref url) = profile.api_base_url
        && !(url.starts_with("https://") || url.starts_with("http://"))
    {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "API 中转地址必须以 https:// 或 http:// 开头",
        ));
    }

    profile.proxy_url = profile
        .proxy_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref proxy) = profile.proxy_url
        && !(proxy.starts_with("http://")
            || proxy.starts_with("socks5://")
            || proxy.starts_with("socks5h://"))
    {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "代理地址仅支持 http:// 或 socks5://",
        ));
    }

    // 非默认账号未填隔离目录时，自动分配 ~/.meshagent/accounts/<id> 并设置 0o700
    if is_default_account_id(&profile.id) {
        profile.home_dir = None;
    } else {
        let custom_dir = profile
            .home_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        profile.home_dir = Some(custom_dir.unwrap_or_else(|| {
            state
                .data_dir
                .join("accounts")
                .join(&profile.id)
                .to_string_lossy()
                .into_owned()
        }));
    }

    if let Some(raw_key) = api_key {
        let trimmed = raw_key.trim();
        let val = (!trimmed.is_empty()).then_some(trimmed);
        state
            .store
            .set_account_secret(&profile.id, val)
            .await
            .map_err(ErrorPayload::from)?;
    }
    profile.has_api_key = state
        .store
        .get_account_secret(&profile.id)
        .await
        .map_err(ErrorPayload::from)?
        .is_some();

    state
        .store
        .save_account(&profile)
        .await
        .map_err(ErrorPayload::from)?;
    Ok(profile)
}

pub(crate) async fn delete_account(
    state: &AppState,
    account_id: &str,
) -> Result<bool, ErrorPayload> {
    state
        .store
        .delete_account(account_id)
        .await
        .map_err(Into::into)
}

#[derive(Default)]
struct BucketAcc {
    input_tokens: u64,
    output_tokens: u64,
    turns: u32,
}

/// 汇总各厂商「本机默认登录」与隔离账号的登录态与近 5 小时 / 近 7 天真实用量统计。
pub(crate) async fn probe_quotas(
    state: &AppState,
    provider_filter: Option<ProviderKind>,
) -> Result<Vec<AccountQuota>, ErrorPayload> {
    let now = chrono::Utc::now().timestamp_millis();
    let since_7d = now.saturating_sub(SEVEN_DAYS_MS);
    let since_5h = now.saturating_sub(FIVE_HOURS_MS);

    let events = state
        .store
        .list_turn_events_since(since_7d)
        .await
        .map_err(ErrorPayload::from)?;
    let mut acc_5h: HashMap<(ProviderKind, Option<String>), BucketAcc> = HashMap::new();
    let mut acc_7d: HashMap<(ProviderKind, Option<String>), BucketAcc> = HashMap::new();

    for env in events {
        if let Event::TurnFinished {
            provider: Some(prov),
            account_id,
            usage,
            ..
        } = env.event
        {
            let norm_acct = account_id.filter(|id| !is_default_account_id(id));
            let key = (prov, norm_acct);
            let (inp, out) = usage
                .as_ref()
                .map_or((0, 0), |u| (u.input_tokens, u.output_tokens));
            let e7 = acc_7d.entry(key.clone()).or_default();
            e7.input_tokens = e7.input_tokens.saturating_add(inp);
            e7.output_tokens = e7.output_tokens.saturating_add(out);
            e7.turns = e7.turns.saturating_add(1);

            if env.ts >= since_5h {
                let e5 = acc_5h.entry(key).or_default();
                e5.input_tokens = e5.input_tokens.saturating_add(inp);
                e5.output_tokens = e5.output_tokens.saturating_add(out);
                e5.turns = e5.turns.saturating_add(1);
            }
        }
    }

    let stored = state
        .store
        .list_accounts()
        .await
        .map_err(ErrorPayload::from)?;
    let providers: Vec<ProviderKind> = match provider_filter {
        Some(kind) => vec![kind],
        None => state
            .providers
            .probe_all()
            .await
            .into_iter()
            .map(|p| p.kind)
            .collect(),
    };

    let mut out = Vec::new();
    for kind in providers {
        let def_id = default_account_id(kind);
        let default_profile =
            stored
                .iter()
                .find(|a| a.id == def_id)
                .cloned()
                .unwrap_or(AccountProfile {
                    id: def_id.clone(),
                    provider: kind,
                    label: "本机登录".to_owned(),
                    home_dir: None,
                    api_base_url: None,
                    has_api_key: false,
                    proxy_url: None,
                    block_cn_direct: false,
                });
        out.push(build_quota_item(None, &default_profile, &acc_5h, &acc_7d));

        for profile in stored
            .iter()
            .filter(|a| a.provider == kind && a.id != def_id)
        {
            out.push(build_quota_item(
                Some(profile.id.clone()),
                profile,
                &acc_5h,
                &acc_7d,
            ));
        }
    }
    Ok(out)
}

fn build_quota_item(
    account_id: Option<String>,
    profile: &AccountProfile,
    acc_5h: &HashMap<(ProviderKind, Option<String>), BucketAcc>,
    acc_7d: &HashMap<(ProviderKind, Option<String>), BucketAcc>,
) -> AccountQuota {
    let key = (profile.provider, account_id.clone());
    let b5 = acc_5h.get(&key);
    let b7 = acc_7d.get(&key);
    let logged_in = check_account_logged_in(profile);
    let plan_label = if profile.has_api_key || profile.api_base_url.is_some() {
        Some("API 中转/密钥".to_owned())
    } else if logged_in {
        Some("官方本机登录".to_owned())
    } else {
        None
    };
    AccountQuota {
        account_id,
        provider: profile.provider,
        label: profile.label.clone(),
        logged_in,
        plan_label,
        buckets: vec![
            QuotaBucket {
                label: "近 5 小时（本地统计）".to_owned(),
                source: QuotaSource::LocalStats,
                remaining_percent: None,
                resets_at: None,
                input_tokens: b5.map_or(0, |v| v.input_tokens),
                output_tokens: b5.map_or(0, |v| v.output_tokens),
                turns: b5.map_or(0, |v| v.turns),
            },
            QuotaBucket {
                label: "近 7 天（本地统计）".to_owned(),
                source: QuotaSource::LocalStats,
                remaining_percent: None,
                resets_at: None,
                input_tokens: b7.map_or(0, |v| v.input_tokens),
                output_tokens: b7.map_or(0, |v| v.output_tokens),
                turns: b7.map_or(0, |v| v.turns),
            },
        ],
    }
}

pub(crate) async fn test_proxy(state: &AppState, proxy_url: &str, block_cn_direct: bool) -> Reply {
    let policy = if block_cn_direct {
        EgressPolicy::ProxyOnly
    } else {
        EgressPolicy::ProxyWarnOnly
    };
    match state.egress.resolve(Some(proxy_url), policy).await {
        Ok(resolved) => Reply::ProxyCheck {
            ok: true,
            exit_country: resolved.exit_country,
            latency_ms: resolved.latency_ms,
            detail: String::new(),
        },
        Err(err) => Reply::ProxyCheck {
            ok: false,
            exit_country: None,
            latency_ms: None,
            detail: err.to_string(),
        },
    }
}
