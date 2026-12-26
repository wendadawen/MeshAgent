//! Hub 可调设置（名称、空闲休眠、派工模型、模型偏好、自动压缩、内置浏览器 MCP 与中继）：落盘到 meta 表，修改后即时生效。

use std::collections::BTreeMap;
use std::sync::Arc;

use mesh_protocol::{HubSettings, ModelPref, ModelPrefs, ProviderKind};
use mesh_providers::normalize_auto_compact;
use mesh_transport::{sanitize_relay_url_for_pairing, validate_relay_url};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock, watch};

use crate::gateway::AppState;
use crate::sessions::{
    DEFAULT_IDLE_MINUTES, DELEGATED_MODELS_KEY, SessionManager, clean_delegated_models,
};
use crate::storage::{SqliteStore, StoreError};

const NAME_KEY: &str = "hub_name";
const IDLE_KEY: &str = "idle_minutes";
const RELAY_URL_KEY: &str = "hub_relay_url";
const AUTO_COMPACT_KEY: &str = "hub_auto_compact";
const BROWSER_MCP_KEY: &str = "browser_mcp_enabled";
const MODEL_PREFS_KEY: &str = "model_prefs";
const NAME_MAX_CHARS: usize = 32;
const IDLE_MAX_MINUTES: u32 = 24 * 60;
const MAX_MODELS_PER_PROVIDER: usize = 256;
const MAX_MODEL_NAME_CHARS: usize = 128;

impl crate::ServerConfig {
    /// 启动参数与运行时改名共用同一套名称规则。
    pub fn normalize_node_name(raw: &str) -> Result<String, String> {
        let name = raw.trim();
        if name.is_empty() || name.chars().count() > NAME_MAX_CHARS {
            return Err(format!("名称需为 1–{NAME_MAX_CHARS} 个字符"));
        }
        if crate::gateway::auth::has_forbidden_name_char(name) {
            return Err("名称不能包含控制字符、零宽字符或双向文本控制符".into());
        }
        Ok(name.to_owned())
    }
}

#[derive(Debug, Error)]
pub(crate) enum SettingsError {
    #[error("{0}")]
    Invalid(String),
    #[error("存储读写失败: {0}")]
    Storage(#[from] StoreError),
}

/// 修改 Hub 设置的增量补丁（未填字段保持不变）。
#[derive(Default)]
pub(crate) struct SettingsPatch {
    pub name: Option<String>,
    pub idle_minutes: Option<u32>,
    pub delegated_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    pub relay_url: Option<String>,
    pub auto_compact: Option<BTreeMap<ProviderKind, String>>,
    pub browser_mcp_enabled: Option<bool>,
    pub hidden_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    pub pinned_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
}

struct UpdateOutcome {
    settings: HubSettings,
    changed_auto_compact: Vec<ProviderKind>,
    browser_mcp_changed: bool,
}

pub(crate) struct SettingsService {
    store: Arc<SqliteStore>,
    current: RwLock<HubSettings>,
    update_lock: Mutex<()>,
    relay_tx: watch::Sender<Option<String>>,
}

impl SettingsService {
    /// 读取已保存的设置；从未改过名时沿用启动参数里的节点名。
    pub async fn load(store: Arc<SqliteStore>, default_name: String) -> Result<Self, StoreError> {
        let name = store
            .get_meta(NAME_KEY)
            .await?
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(default_name);
        let idle_minutes = store
            .get_meta(IDLE_KEY)
            .await?
            .and_then(|value| value.parse::<u32>().ok())
            .map(|value| value.min(IDLE_MAX_MINUTES))
            .unwrap_or(DEFAULT_IDLE_MINUTES);
        let delegated_models = store
            .get_meta(DELEGATED_MODELS_KEY)
            .await?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .map(clean_delegated_models)
            .unwrap_or_default();
        let relay_url = store
            .get_meta(RELAY_URL_KEY)
            .await?
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty());
        let auto_compact = store
            .get_meta(AUTO_COMPACT_KEY)
            .await?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let browser_mcp_enabled = store
            .get_meta(BROWSER_MCP_KEY)
            .await?
            .map(|raw| {
                let t = raw.trim();
                t != "0" && !t.eq_ignore_ascii_case("false")
            })
            .unwrap_or(true);
        let model_prefs = load_model_prefs(store.get_meta(MODEL_PREFS_KEY).await?);
        let (relay_tx, _) = watch::channel(relay_url.clone());
        Ok(Self {
            store,
            current: RwLock::new(HubSettings {
                name,
                idle_minutes,
                delegated_models,
                relay_url,
                auto_compact,
                browser_mcp_enabled,
                model_prefs,
            }),
            update_lock: Mutex::new(()),
            relay_tx,
        })
    }

    pub fn subscribe_relay(&self) -> watch::Receiver<Option<String>> {
        self.relay_tx.subscribe()
    }

    pub async fn get(&self) -> HubSettings {
        self.current.read().await.clone()
    }

    /// 记录某 Agent 最近一次用户显式确认的模型配置；返回 `Ok(true)` 表示有变更并已落盘。
    pub(crate) async fn record_model_pref(
        &self,
        provider: ProviderKind,
        pref: ModelPref,
    ) -> Result<bool, SettingsError> {
        let cleaned =
            clean_model_pref(pref).ok_or_else(|| SettingsError::Invalid("模型不能为空".into()))?;
        // 与 update 共用写锁串行化落盘，绝不持 RwLock::write 跨越 SQLite I/O。
        let _write_guard = self.update_lock.lock().await;
        let prev = self.current.read().await.model_prefs.clone();
        let mut next = prev.clone();
        next.last_provider = Some(provider);
        next.by_provider.insert(provider, cleaned);
        if next == prev {
            return Ok(false);
        }
        let encoded = serde_json::to_string(&next)
            .map_err(|err| SettingsError::Invalid(format!("模型偏好序列化失败: {err}")))?;
        self.store.set_meta(MODEL_PREFS_KEY, &encoded).await?;
        let mut current = self.current.write().await;
        current.model_prefs = next;
        Ok(true)
    }

    /// 运行时由 apply 持有 update_lock，current 的写锁只保护提交后的快照替换。
    async fn update(&self, patch: SettingsPatch) -> Result<UpdateOutcome, SettingsError> {
        let prev = self.current.read().await.clone();
        let mut next = prev.clone();
        if let Some(name) = patch.name {
            next.name =
                crate::ServerConfig::normalize_node_name(&name).map_err(SettingsError::Invalid)?;
        }
        if let Some(minutes) = patch.idle_minutes {
            if minutes > IDLE_MAX_MINUTES {
                return Err(SettingsError::Invalid("空闲休眠最长 24 小时".into()));
            }
            next.idle_minutes = minutes;
        }
        if let Some(map) = patch.delegated_models {
            next.delegated_models = validate_model_list_map("派工授权模型", map)?;
        }
        if let Some(raw_relay) = patch.relay_url {
            let trimmed = raw_relay.trim();
            next.relay_url = if trimmed.is_empty() {
                None
            } else {
                let validated = validate_relay_url(trimmed)
                    .map_err(|err| SettingsError::Invalid(err.to_string()))?;
                // 若前端提交的是同域名的脱敏地址（未携带非空 ?token= 查询串），保留已存口令防止微调设置时误清空。
                let same_base_without_token = !has_nonempty_query(&validated)
                    && prev.relay_url.as_deref().is_some_and(|old| {
                        normalize_relay_base_for_compare(old)
                            == normalize_relay_base_for_compare(&validated)
                    });
                if same_base_without_token {
                    prev.relay_url.clone()
                } else {
                    Some(validated)
                }
            };
        }
        if let Some(map) = patch.auto_compact {
            next.auto_compact = clean_auto_compact(map)?;
        }
        if let Some(enabled) = patch.browser_mcp_enabled {
            next.browser_mcp_enabled = enabled;
        }
        let encoded_model_prefs = apply_visibility_patch(
            &mut next.model_prefs,
            patch.hidden_models,
            patch.pinned_models,
        )?;
        let changed_auto_compact = diff_auto_compact(&prev.auto_compact, &next.auto_compact);
        let browser_mcp_changed = prev.browser_mcp_enabled != next.browser_mcp_enabled;
        let idle_str = next.idle_minutes.to_string();
        let encoded_delegated = serde_json::to_string(&next.delegated_models)
            .map_err(|err| SettingsError::Invalid(format!("派工授权列表序列化失败: {err}")))?;
        let encoded_auto_compact = serde_json::to_string(&next.auto_compact)
            .map_err(|err| SettingsError::Invalid(format!("自动压缩策略序列化失败: {err}")))?;
        let relay_str = next.relay_url.as_deref().unwrap_or("");
        let browser_str = if next.browser_mcp_enabled { "1" } else { "0" };
        let mut batch = vec![
            (NAME_KEY, next.name.as_str()),
            (IDLE_KEY, idle_str.as_str()),
            (DELEGATED_MODELS_KEY, encoded_delegated.as_str()),
            (RELAY_URL_KEY, relay_str),
            (AUTO_COMPACT_KEY, encoded_auto_compact.as_str()),
            (BROWSER_MCP_KEY, browser_str),
        ];
        if let Some(ref encoded) = encoded_model_prefs {
            batch.push((MODEL_PREFS_KEY, encoded.as_str()));
        }
        self.store.set_meta_batch(&batch).await?;
        let relay_changed = {
            let mut current = self.current.write().await;
            let changed = current.relay_url != next.relay_url;
            *current = next.clone();
            changed
        };
        if relay_changed {
            self.relay_tx.send_replace(next.relay_url.clone());
        }
        Ok(UpdateOutcome {
            settings: next,
            changed_auto_compact,
            browser_mcp_changed,
        })
    }
}

/// 初次装配与运行时发布使用同一组轻量缓存。
pub(super) async fn sync_sessions(sessions: &SessionManager, settings: &HubSettings) {
    sessions.set_idle_minutes(settings.idle_minutes);
    sessions
        .set_auto_compact(settings.auto_compact.clone())
        .await;
    sessions
        .set_delegated_models(settings.delegated_models.clone())
        .await;
    sessions.set_browser_mcp_enabled(settings.browser_mcp_enabled);
}

/// 按提交顺序发布所有设置副本，再回收需要重载的空闲驱动；传入调用方 `link_id` 时在写锁内复核未撤销。
#[cfg(test)]
pub(crate) async fn apply(
    state: &AppState,
    patch: SettingsPatch,
) -> Result<HubSettings, SettingsError> {
    apply_as(state, None, patch).await
}

/// 在 `update_lock` 写锁内复核调用方 Link 仍有效后落盘并发布设置。
pub(crate) async fn apply_as(
    state: &AppState,
    caller_link_id: Option<&str>,
    patch: SettingsPatch,
) -> Result<HubSettings, SettingsError> {
    let publish = state.settings.update_lock.lock().await;
    if let Some(link_id) = caller_link_id
        && let Err(err) = state.auth.link(link_id).await
    {
        return Err(SettingsError::Invalid(err.to_string()));
    }
    let renamed = patch.name.is_some();
    let UpdateOutcome {
        settings,
        changed_auto_compact,
        browser_mcp_changed,
    } = state.settings.update(patch).await?;
    sync_sessions(&state.sessions, &settings).await;
    if let Some(proxy) = &state.web_proxy {
        proxy.set_enabled(settings.browser_mcp_enabled);
    }
    if renamed
        && !*state.shutdown_rx.borrow()
        && let Err(err) = state.discovery.write(&settings.name).await
    {
        tracing::warn!("改名后更新服务发现文件失败: {err}");
    }
    drop(publish);
    if browser_mcp_changed {
        state.sessions.mark_all_mcp_dirty().await;
    }
    for provider in changed_auto_compact {
        let reaped = state.sessions.reap_idle_provider(provider).await;
        if reaped > 0 {
            tracing::info!(
                provider = provider.as_str(),
                reaped,
                "自动压缩策略变更，已休眠空闲会话以便下轮热重载生效"
            );
        }
    }
    Ok(settings)
}

fn load_model_prefs(raw: Option<String>) -> ModelPrefs {
    raw.and_then(|value| serde_json::from_str::<ModelPrefs>(&value).ok())
        .map(clean_model_prefs)
        .unwrap_or_default()
}

fn clean_model_pref(pref: ModelPref) -> Option<ModelPref> {
    let model = pref.model.trim();
    if model.is_empty() {
        return None;
    }
    let effort = pref
        .effort
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let context_tier = pref
        .context_tier
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty());
    Some(ModelPref {
        model: model.to_owned(),
        effort,
        fast: pref.fast,
        thinking: pref.thinking,
        context_tier,
    })
}

fn clean_model_prefs(raw: ModelPrefs) -> ModelPrefs {
    let by_provider: BTreeMap<ProviderKind, ModelPref> = raw
        .by_provider
        .into_iter()
        .filter_map(|(provider, pref)| clean_model_pref(pref).map(|clean| (provider, clean)))
        .collect();
    let last_provider = raw
        .last_provider
        .filter(|provider| by_provider.contains_key(provider));
    ModelPrefs {
        last_provider,
        by_provider,
        hidden_models: clean_delegated_models(raw.hidden_models),
        pinned_models: clean_delegated_models(raw.pinned_models),
    }
}

fn apply_visibility_patch(
    next: &mut ModelPrefs,
    hidden_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    pinned_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
) -> Result<Option<String>, SettingsError> {
    if hidden_models.is_none() && pinned_models.is_none() {
        return Ok(None);
    }
    if let Some(map) = hidden_models {
        next.hidden_models = validate_model_list_map("隐藏模型", map)?;
    }
    if let Some(map) = pinned_models {
        next.pinned_models = validate_model_list_map("置顶模型", map)?;
    }
    for (provider, hidden) in &next.hidden_models {
        if let Some(pinned) = next.pinned_models.get(provider)
            && hidden.iter().any(|model| pinned.contains(model))
        {
            return Err(SettingsError::Invalid(
                "同一模型不能同时设为隐藏和置顶".into(),
            ));
        }
    }
    serde_json::to_string(next)
        .map(Some)
        .map_err(|err| SettingsError::Invalid(format!("模型偏好序列化失败: {err}")))
}

fn validate_model_list_map(
    label: &str,
    map: BTreeMap<ProviderKind, Vec<String>>,
) -> Result<BTreeMap<ProviderKind, Vec<String>>, SettingsError> {
    for list in map.values() {
        for raw in list {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.chars().count() > MAX_MODEL_NAME_CHARS {
                return Err(SettingsError::Invalid(format!(
                    "{label}名称长度不能超过 {MAX_MODEL_NAME_CHARS} 个字符"
                )));
            }
            if crate::gateway::auth::has_forbidden_name_char(trimmed) {
                return Err(SettingsError::Invalid(format!(
                    "{label}名称不能包含控制字符、零宽字符或双向文本控制符"
                )));
            }
        }
    }
    let cleaned = clean_delegated_models(map);
    for list in cleaned.values() {
        if list.len() > MAX_MODELS_PER_PROVIDER {
            return Err(SettingsError::Invalid(format!(
                "单个 Agent 的{label}不能超过 {MAX_MODELS_PER_PROVIDER} 条"
            )));
        }
    }
    Ok(cleaned)
}

fn has_nonempty_query(url: &str) -> bool {
    let without_hash = url.split('#').next().unwrap_or(url);
    without_hash
        .split_once('?')
        .is_some_and(|(_, query)| !query.is_empty())
}

/// 比较脱敏中继基址时统一大小写、空查询与默认端口（`:443` / `:80`）。
fn normalize_relay_base_for_compare(raw: &str) -> String {
    let sanitized = sanitize_relay_url_for_pairing(raw);
    let Some((scheme_raw, rest)) = sanitized.split_once("://") else {
        return sanitized.to_ascii_lowercase();
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "wss" => Some("443"),
        "ws" => Some("80"),
        _ => None,
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let normalized_authority = if let Some(host_end) = authority.rfind(']') {
        let host = authority[..=host_end].to_ascii_lowercase();
        let tail = &authority[host_end + 1..];
        match (tail.strip_prefix(':'), default_port) {
            (Some(port), Some(def)) if port == def => host,
            _ => format!("{host}{tail}"),
        }
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        let host_lower = host.to_ascii_lowercase();
        if default_port == Some(port) {
            host_lower
        } else {
            format!("{host_lower}:{port}")
        }
    } else {
        authority.to_ascii_lowercase()
    };
    let trimmed_path = path.trim_end_matches('/');
    format!("{scheme}://{normalized_authority}{trimmed_path}")
}

fn clean_auto_compact(
    raw: BTreeMap<ProviderKind, String>,
) -> Result<BTreeMap<ProviderKind, String>, SettingsError> {
    let mut out = BTreeMap::new();
    for (provider, value) in raw {
        if let Some(normalized) =
            normalize_auto_compact(provider, &value).map_err(SettingsError::Invalid)?
        {
            out.insert(provider, normalized);
        }
    }
    Ok(out)
}

fn diff_auto_compact(
    prev: &BTreeMap<ProviderKind, String>,
    next: &BTreeMap<ProviderKind, String>,
) -> Vec<ProviderKind> {
    prev.keys()
        .chain(next.keys())
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|provider| prev.get(provider) != next.get(provider))
        .collect()
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;
