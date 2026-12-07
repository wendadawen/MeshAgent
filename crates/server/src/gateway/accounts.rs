//! 账号隔离管理、多桶额度统计与出口代理探测。

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use mesh_protocol::{
    AccountProfile, AccountQuota, ErrorCode, ErrorPayload, Event, ProviderKind, QuotaBucket,
    QuotaSource, Reply,
};
use mesh_providers::{
    EgressPolicy, check_account_logged_in, default_account_id, is_default_account_id,
    proxy_env_vars,
};
use uuid::Uuid;

use crate::gateway::AppState;

const FIVE_HOURS_MS: i64 = 5 * 60 * 60 * 1000;
const SEVEN_DAYS_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const LABEL_MAX_CHARS: usize = 32;
const ACCOUNT_ID_MAX_LEN: usize = 64;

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
        validate_account_id(&id, profile.provider)?;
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

    // 非默认账号未填隔离目录时，自动分配 ~/.meshagent/accounts/<id>；自定义目录严格校验防路径遍历与敏感目录破坏
    if is_default_account_id(&profile.id) {
        profile.home_dir = None;
    } else {
        let existing_accounts = state
            .store
            .list_accounts()
            .await
            .map_err(ErrorPayload::from)?;
        let custom_dir = profile
            .home_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let resolved_dir = match custom_dir {
            Some(dir) => {
                validate_custom_home_dir(&dir, &profile.id, &state.data_dir, &existing_accounts)?
            }
            None => state
                .data_dir
                .join("accounts")
                .join(&profile.id)
                .to_string_lossy()
                .into_owned(),
        };
        profile.home_dir = Some(resolved_dir);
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
    state
        .sessions
        .stop_sessions_for_account(profile.provider, &profile.id)
        .await;
    state.providers.invalidate(profile.provider).await;
    Ok(profile)
}

pub(crate) async fn delete_account(
    state: &AppState,
    account_id: &str,
) -> Result<bool, ErrorPayload> {
    let existing = state
        .store
        .list_accounts()
        .await
        .map_err(ErrorPayload::from)?
        .into_iter()
        .find(|a| a.id == account_id);
    let removed = state
        .store
        .delete_account(account_id)
        .await
        .map_err(ErrorPayload::from)?;
    if let Some(profile) = existing {
        state
            .sessions
            .stop_sessions_for_account(profile.provider, &profile.id)
            .await;
        state.providers.invalidate(profile.provider).await;
        if removed
            && !is_default_account_id(&profile.id)
            && let Some(home) = profile.home_dir.as_deref()
        {
            cleanup_managed_account_dir(&state.data_dir, &profile.id, Path::new(home));
        }
    }
    Ok(removed)
}

/// 为模型探测解析各厂商默认账号的出口代理环境变量；若开启防国内直连且出口未通过，则阻止直连探测。
pub(crate) async fn resolve_probe_egress(
    state: &AppState,
) -> (
    HashMap<ProviderKind, Vec<(String, String)>>,
    HashSet<ProviderKind>,
) {
    let mut env_map = HashMap::new();
    let mut blocked = HashSet::new();
    let Ok(accounts) = state.store.list_accounts().await else {
        return (env_map, blocked);
    };
    for kind in [ProviderKind::Cursor, ProviderKind::Agy] {
        let def_id = default_account_id(kind);
        let Some(profile) = accounts.iter().find(|a| a.id == def_id) else {
            continue;
        };
        if !profile.block_cn_direct && profile.proxy_url.is_none() {
            continue;
        }
        let policy = if profile.block_cn_direct {
            EgressPolicy::ProxyOnly
        } else {
            EgressPolicy::ProxyWarnOnly
        };
        match state
            .egress
            .resolve(profile.proxy_url.as_deref(), policy)
            .await
        {
            Ok(resolved) => {
                if let Some(local_url) = resolved.local_http_url {
                    env_map.insert(kind, proxy_env_vars(&local_url));
                }
            }
            Err(_) if profile.block_cn_direct => {
                blocked.insert(kind);
            }
            Err(_) => {}
        }
    }
    (env_map, blocked)
}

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
    fn record(&mut self, usage: Option<&mesh_protocol::TurnUsage>) {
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
    // 早期历史回合事件可能未写 provider/account_id，通过会话表兜底归属，避免静默漏算。
    let session_owners: HashMap<String, (ProviderKind, Option<String>)> = state
        .store
        .list_sessions(true, None)
        .await
        .map_err(ErrorPayload::from)?
        .into_iter()
        .map(|s| (s.id, (s.provider, s.account_id)))
        .collect();

    let mut acc_5h: HashMap<(ProviderKind, Option<String>), BucketAcc> = HashMap::new();
    let mut acc_7d: HashMap<(ProviderKind, Option<String>), BucketAcc> = HashMap::new();

    for env in events {
        if let Event::TurnFinished {
            provider,
            account_id,
            usage,
            ..
        } = env.event
        {
            let owner = env
                .session_id
                .as_deref()
                .and_then(|sid| session_owners.get(sid));
            let Some(prov) = provider.or_else(|| owner.map(|(p, _)| *p)) else {
                continue;
            };
            let norm_acct = account_id
                .or_else(|| owner.and_then(|(_, acct)| acct.clone()))
                .filter(|id| !is_default_account_id(id));
            let key = (prov, norm_acct);
            acc_7d
                .entry(key.clone())
                .or_default()
                .record(usage.as_ref());

            if env.ts >= since_5h {
                acc_5h.entry(key).or_default().record(usage.as_ref());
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
        None => state.providers.registered_kinds(),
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

fn build_bucket(label: &str, acc: Option<&BucketAcc>) -> QuotaBucket {
    QuotaBucket {
        label: label.to_owned(),
        source: QuotaSource::LocalStats,
        remaining_percent: None,
        resets_at: None,
        input_tokens: acc.map_or(0, |v| v.input_tokens),
        output_tokens: acc.map_or(0, |v| v.output_tokens),
        cache_read_tokens: acc.map_or(0, |v| v.cache_read_tokens),
        cache_creation_tokens: acc.map_or(0, |v| v.cache_creation_tokens),
        has_token_usage: acc.is_some_and(|v| v.has_token_usage),
        turns: acc.map_or(0, |v| v.turns),
    }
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
        buckets: vec![build_bucket("近 5 小时", b5), build_bucket("近 7 天", b7)],
    }
}

pub(crate) async fn test_proxy(state: &AppState, proxy_url: &str, block_cn_direct: bool) -> Reply {
    let policy = if block_cn_direct {
        EgressPolicy::ProxyOnly
    } else {
        EgressPolicy::ProxyWarnOnly
    };
    match state.egress.check_proxy(proxy_url, policy).await {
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

fn validate_account_id(id: &str, provider: ProviderKind) -> Result<(), ErrorPayload> {
    if id.len() > ACCOUNT_ID_MAX_LEN
        || id.contains("..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "账号 ID 仅允许字母、数字及 - _ . :，且长度不超过 64",
        ));
    }
    if id.starts_with("default:") && id != default_account_id(provider) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "保留前缀 default: 仅限当前厂商的本机默认账号",
        ));
    }
    Ok(())
}

fn validate_custom_home_dir(
    raw: &str,
    self_id: &str,
    data_dir: &Path,
    existing: &[AccountProfile],
) -> Result<String, ErrorPayload> {
    let path = Path::new(raw);
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "自定义隔离目录必须是不含 .. 的绝对路径",
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "自定义隔离目录不允许使用符号链接",
        ));
    }
    let norm = normalize_path(path);
    if norm.parent().is_none() {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "隔离目录不能指向根目录",
        ));
    }
    let norm_data = normalize_path(data_dir);
    let managed_root = norm_data.join("accounts");
    if (paths_overlap(&norm, &norm_data) && !norm.starts_with(&managed_root))
        || norm == managed_root
    {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            "隔离目录不能指向 MeshAgent 内部数据或密钥目录",
        ));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let norm_home = normalize_path(&home);
        if norm == norm_home {
            return Err(ErrorPayload::new(
                ErrorCode::InvalidInput,
                "隔离目录不能直接指向用户主目录",
            ));
        }
        for forbidden in [".ssh", ".aws", ".gnupg", ".kube", ".config"] {
            if paths_overlap(&norm, &norm_home.join(forbidden)) {
                return Err(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    format!("隔离目录不能指向敏感系统目录 ~/{forbidden}"),
                ));
            }
        }
    }
    for other in existing {
        if other.id == self_id {
            continue;
        }
        if let Some(other_dir) = other.home_dir.as_deref() {
            let norm_other = normalize_path(Path::new(other_dir));
            if paths_overlap(&norm, &norm_other) {
                return Err(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "隔离目录与已有账号目录重叠",
                ));
            }
        }
    }
    Ok(norm.to_string_lossy().into_owned())
}

fn cleanup_managed_account_dir(data_dir: &Path, account_id: &str, home: &Path) {
    let expected = normalize_path(&data_dir.join("accounts").join(account_id));
    let actual = normalize_path(home);
    if actual == expected
        && expected.exists()
        && let Err(err) = std::fs::remove_dir_all(&expected)
    {
        tracing::warn!(path = %expected.display(), "清理已删除账号隔离目录失败: {err}");
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.components().collect())
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests {
    use mesh_protocol::TurnUsage;

    use super::*;

    #[test]
    fn bucket_tracks_cache_tokens_and_distinguishes_missing_usage() {
        let mut without_usage = BucketAcc::default();
        without_usage.record(None);
        let b_empty = build_bucket("近 5 小时", Some(&without_usage));
        assert_eq!(b_empty.turns, 1);
        assert!(!b_empty.has_token_usage);
        assert_eq!(b_empty.input_tokens, 0);

        let mut with_usage = BucketAcc::default();
        with_usage.record(Some(&TurnUsage {
            input_tokens: 1000,
            output_tokens: 200,
            total_tokens: 1200,
            cache_read_tokens: 800,
            cache_creation_tokens: 100,
        }));
        let b_full = build_bucket("近 7 天", Some(&with_usage));
        assert_eq!(b_full.turns, 1);
        assert!(b_full.has_token_usage);
        assert_eq!(b_full.input_tokens, 1000);
        assert_eq!(b_full.cache_read_tokens, 800);
        assert_eq!(b_full.cache_creation_tokens, 100);
    }
}
