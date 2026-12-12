//! Hub 可调设置（名称、空闲休眠）：落盘到 meta 表，修改后即时生效。

mod model_prefs;

use std::collections::BTreeMap;
use std::sync::Arc;

use mesh_protocol::{HubSettings, ProviderKind};
use mesh_providers::normalize_auto_compact;
use mesh_transport::{sanitize_relay_url_for_pairing, validate_relay_url};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock, watch};

use crate::gateway::AppState;
use crate::sessions::DEFAULT_IDLE_MINUTES;
use crate::storage::{Store, StoreError};

const NAME_KEY: &str = "hub_name";
const IDLE_KEY: &str = "idle_minutes";
const ENABLED_MODELS_KEY: &str = "enabled_models";
const DELEGATED_MODELS_KEY: &str = "delegated_models";
const RELAY_URL_KEY: &str = "hub_relay_url";
const AUTO_COMPACT_KEY: &str = "hub_auto_compact";
const NAME_MAX_CHARS: usize = 32;
const IDLE_MAX_MINUTES: u32 = 24 * 60;

#[derive(Debug, Error)]
pub(crate) enum SettingsError {
    #[error("{0}")]
    Invalid(String),
    #[error("存储读写失败: {0}")]
    Storage(#[from] StoreError),
}

pub(crate) struct SettingsService {
    store: Arc<dyn Store>,
    current: RwLock<HubSettings>,
    update_lock: Mutex<()>,
    relay_tx: watch::Sender<Option<String>>,
}

impl SettingsService {
    /// 读取已保存的设置；从未改过名时沿用启动参数里的节点名。
    pub async fn load(store: Arc<dyn Store>, default_name: String) -> Result<Self, StoreError> {
        let name = store
            .get_meta(NAME_KEY)
            .await?
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(default_name);
        let idle_minutes = store
            .get_meta(IDLE_KEY)
            .await?
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_IDLE_MINUTES);
        let enabled_models = store
            .get_meta(ENABLED_MODELS_KEY)
            .await?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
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
        let model_prefs =
            model_prefs::load_model_prefs(store.get_meta(model_prefs::MODEL_PREFS_KEY).await?);
        let (relay_tx, _) = watch::channel(relay_url.clone());
        Ok(Self {
            store,
            current: RwLock::new(HubSettings {
                name,
                idle_minutes,
                enabled_models,
                delegated_models,
                relay_url,
                auto_compact,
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

    async fn update(
        &self,
        name: Option<String>,
        idle_minutes: Option<u32>,
        enabled_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
        delegated_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
        relay_url: Option<String>,
        auto_compact: Option<BTreeMap<ProviderKind, String>>,
    ) -> Result<(HubSettings, Vec<ProviderKind>), SettingsError> {
        // 写互斥锁串行化更新，绝不持 RwLock::write 跨越 SQLite I/O 阻塞读请求。
        let _write_guard = self.update_lock.lock().await;
        let prev = self.current.read().await.clone();
        let mut next = prev.clone();
        if let Some(name) = name {
            let name = name.trim();
            if name.is_empty() || name.chars().count() > NAME_MAX_CHARS {
                return Err(SettingsError::Invalid(format!(
                    "名称需为 1–{NAME_MAX_CHARS} 个字符"
                )));
            }
            next.name = name.to_owned();
        }
        if let Some(minutes) = idle_minutes {
            if minutes > IDLE_MAX_MINUTES {
                return Err(SettingsError::Invalid("空闲休眠最长 24 小时".into()));
            }
            next.idle_minutes = minutes;
        }
        if let Some(map) = enabled_models {
            next.enabled_models = clean_enabled_models(map);
        }
        if let Some(map) = delegated_models {
            next.delegated_models = clean_delegated_models(map);
        }
        if let Some(raw_relay) = relay_url {
            let trimmed = raw_relay.trim();
            next.relay_url = if trimmed.is_empty() {
                None
            } else {
                let validated = validate_relay_url(trimmed)
                    .map_err(|err| SettingsError::Invalid(err.to_string()))?;
                // 若前端提交的是同域名的脱敏地址（未携带 ?token=），保留已存口令防止微调设置时误清空。
                let same_base_without_token = !validated.contains('?')
                    && prev.relay_url.as_deref().is_some_and(|old| {
                        sanitize_relay_url_for_pairing(old)
                            == sanitize_relay_url_for_pairing(&validated)
                    });
                if same_base_without_token {
                    prev.relay_url.clone()
                } else {
                    Some(validated)
                }
            };
        }
        if let Some(map) = auto_compact {
            next.auto_compact = clean_auto_compact(map)?;
        }
        let changed_auto_compact = diff_auto_compact(&prev.auto_compact, &next.auto_compact);
        let idle_str = next.idle_minutes.to_string();
        let encoded_models = serde_json::to_string(&next.enabled_models)
            .map_err(|err| SettingsError::Invalid(format!("模型列表序列化失败: {err}")))?;
        let encoded_delegated = serde_json::to_string(&next.delegated_models)
            .map_err(|err| SettingsError::Invalid(format!("派工授权列表序列化失败: {err}")))?;
        let encoded_auto_compact = serde_json::to_string(&next.auto_compact)
            .map_err(|err| SettingsError::Invalid(format!("自动压缩策略序列化失败: {err}")))?;
        let relay_str = next.relay_url.as_deref().unwrap_or("");
        self.store
            .set_meta_batch(&[
                (NAME_KEY, &next.name),
                (IDLE_KEY, &idle_str),
                (ENABLED_MODELS_KEY, &encoded_models),
                (DELEGATED_MODELS_KEY, &encoded_delegated),
                (RELAY_URL_KEY, relay_str),
                (AUTO_COMPACT_KEY, &encoded_auto_compact),
            ])
            .await?;
        let relay_changed = {
            let mut current = self.current.write().await;
            let changed = current.relay_url != next.relay_url;
            *current = next.clone();
            changed
        };
        if relay_changed {
            let _ = self.relay_tx.send(next.relay_url.clone());
        }
        Ok((next, changed_auto_compact))
    }
}

/// 去除模型 ID 首尾空白与重复项，保持原有顺序。
fn clean_enabled_models(
    raw: BTreeMap<ProviderKind, Vec<String>>,
) -> BTreeMap<ProviderKind, Vec<String>> {
    raw.into_iter()
        .map(|(provider, ids)| {
            let mut deduped = Vec::new();
            for id in ids {
                let trimmed = id.trim();
                if !trimmed.is_empty() && !deduped.iter().any(|x| x == trimmed) {
                    deduped.push(trimmed.to_owned());
                }
            }
            (provider, deduped)
        })
        .collect()
}

/// 清洗全局派工授权模型列表：去首尾空白、去重并丢弃空厂商桶（空集合即全拒绝）。
fn clean_delegated_models(
    raw: BTreeMap<ProviderKind, Vec<String>>,
) -> BTreeMap<ProviderKind, Vec<String>> {
    clean_enabled_models(raw)
        .into_iter()
        .filter(|(_, ids)| !ids.is_empty())
        .collect()
}

/// 保存修改并同步到会话层休眠阈值、空闲驱动重载、中继监听与服务发现文件。
pub(crate) async fn apply(
    state: &AppState,
    name: Option<String>,
    idle_minutes: Option<u32>,
    enabled_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    delegated_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    relay_url: Option<String>,
    auto_compact: Option<BTreeMap<ProviderKind, String>>,
) -> Result<HubSettings, SettingsError> {
    let renamed = name.is_some();
    let (settings, changed_providers) = state
        .settings
        .update(
            name,
            idle_minutes,
            enabled_models,
            delegated_models,
            relay_url,
            auto_compact,
        )
        .await?;
    state.sessions.set_idle_minutes(settings.idle_minutes);
    state
        .sessions
        .set_auto_compact(settings.auto_compact.clone())
        .await;
    for provider in changed_providers {
        let reaped = state.sessions.reap_idle_provider(provider).await;
        if reaped > 0 {
            tracing::info!(
                provider = provider.as_str(),
                reaped,
                "自动压缩策略变更，已休眠空闲会话以便下轮热重载生效"
            );
        }
    }
    if renamed && let Err(err) = state.discovery.write(&settings.name).await {
        tracing::warn!("改名后更新服务发现文件失败: {err}");
    }
    Ok(settings)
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
    let mut changed = Vec::new();
    for provider in prev.keys().chain(next.keys()) {
        if prev.get(provider) != next.get(provider) && !changed.contains(provider) {
            changed.push(*provider);
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SqliteStore;

    #[tokio::test]
    async fn persists_and_validates_hub_settings() -> Result<(), String> {
        let store: Arc<dyn Store> = Arc::new(
            SqliteStore::open_in_memory()
                .await
                .map_err(|err| err.to_string())?,
        );
        let service = SettingsService::load(Arc::clone(&store), "MacBook".into())
            .await
            .map_err(|err| err.to_string())?;
        let initial = service.get().await;
        assert_eq!(initial.name, "MacBook");
        assert_eq!(initial.idle_minutes, DEFAULT_IDLE_MINUTES);
        assert!(initial.delegated_models.is_empty());

        let mut models = BTreeMap::new();
        models.insert(
            ProviderKind::Cursor,
            vec![
                " grok-4.7 ".into(),
                "grok-4.7".into(),
                "claude-opus-5".into(),
            ],
        );
        let mut auto_compact = BTreeMap::new();
        auto_compact.insert(ProviderKind::Claude, "off".into());
        auto_compact.insert(ProviderKind::Codex, "900K".into());
        let (updated, changed) = service
            .update(
                Some("  工作站 ".into()),
                Some(0),
                Some(models),
                None,
                Some("wss://relay.example.com".into()),
                Some(auto_compact),
            )
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(updated.name, "工作站");
        assert_eq!(updated.idle_minutes, 0);
        assert_eq!(
            updated.relay_url.as_deref(),
            Some("wss://relay.example.com")
        );
        assert_eq!(
            updated.enabled_models.get(&ProviderKind::Cursor),
            Some(&vec!["grok-4.7".to_string(), "claude-opus-5".to_string()])
        );
        assert!(
            updated.delegated_models.is_empty(),
            "更新其他设置和 enabled_models 时绝不能静默授予 delegated_models"
        );
        assert_eq!(
            updated
                .auto_compact
                .get(&ProviderKind::Claude)
                .map(String::as_str),
            Some("off")
        );
        assert_eq!(
            updated
                .auto_compact
                .get(&ProviderKind::Codex)
                .map(String::as_str),
            Some("900000")
        );
        assert_eq!(changed.len(), 2);

        let mut unsupported_agy = BTreeMap::new();
        unsupported_agy.insert(ProviderKind::Agy, "80%".into());
        assert!(
            service
                .update(None, None, None, None, None, Some(unsupported_agy))
                .await
                .is_err()
        );

        assert!(
            service
                .update(Some("   ".into()), None, None, None, None, None)
                .await
                .is_err()
        );
        assert!(
            service
                .update(None, Some(IDLE_MAX_MINUTES + 1), None, None, None, None)
                .await
                .is_err()
        );
        assert!(
            service
                .update(None, None, None, None, Some("https://invalid".into()), None)
                .await
                .is_err()
        );
        assert!(
            service
                .update(
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(BTreeMap::from([(ProviderKind::Agy, "off".into())]))
                )
                .await
                .is_err()
        );
        assert!(
            service
                .update(
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(BTreeMap::from([(ProviderKind::Cursor, "85%".into())]))
                )
                .await
                .is_err()
        );
        assert_eq!(service.get().await, updated);

        let reloaded = SettingsService::load(store, "MacBook".into())
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(reloaded.get().await, updated);
        Ok(())
    }

    #[tokio::test]
    async fn delegated_models_isolated_persisted_and_revoked() -> Result<(), String> {
        let store: Arc<dyn Store> = Arc::new(
            SqliteStore::open_in_memory()
                .await
                .map_err(|err| err.to_string())?,
        );
        // 模拟旧库已有 enabled_models 且 delegated_models 损坏或缺失：必须默认空（全拒绝）。
        store
            .set_meta_batch(&[
                (ENABLED_MODELS_KEY, r#"{"claude":["sonnet"]}"#),
                (DELEGATED_MODELS_KEY, "{invalid-json"),
            ])
            .await
            .map_err(|err| err.to_string())?;

        let service = SettingsService::load(Arc::clone(&store), "Hub".into())
            .await
            .map_err(|err| err.to_string())?;
        let initial = service.get().await;
        assert_eq!(
            initial.enabled_models.get(&ProviderKind::Claude),
            Some(&vec!["sonnet".to_string()])
        );
        assert!(initial.delegated_models.is_empty());

        // 显式写入派工授权：清洗空白/重复/空厂商桶，且不影响 enabled_models。
        let (granted, _) = service
            .update(
                None,
                None,
                None,
                Some(BTreeMap::from([
                    (
                        ProviderKind::Codex,
                        vec![" gpt-5.4 ".into(), "gpt-5.4".into(), "  ".into()],
                    ),
                    (ProviderKind::Cursor, vec![" ".into()]),
                ])),
                None,
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(
            granted.delegated_models,
            BTreeMap::from([(ProviderKind::Codex, vec!["gpt-5.4".to_string()])])
        );
        assert_eq!(granted.enabled_models, initial.enabled_models);

        // 更新其他字段（delegated_models = None）不能重置既有授权。
        let (after_other, _) = service
            .update(
                Some("新名称".into()),
                Some(30),
                Some(BTreeMap::from([(
                    ProviderKind::Claude,
                    vec!["opus".into()],
                )])),
                None,
                None,
                None,
            )
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(after_other.delegated_models, granted.delegated_models);
        assert_eq!(
            after_other.enabled_models,
            BTreeMap::from([(ProviderKind::Claude, vec!["opus".to_string()])])
        );

        // 同次请求其它字段校验失败时，不能静默变更授权。
        assert!(
            service
                .update(
                    Some("   ".into()),
                    None,
                    None,
                    Some(BTreeMap::from([(
                        ProviderKind::Claude,
                        vec!["sonnet".into()],
                    )])),
                    None,
                    None,
                )
                .await
                .is_err()
        );
        assert_eq!(
            service.get().await.delegated_models,
            granted.delegated_models
        );

        // 重载后持久化一致。
        let reloaded = SettingsService::load(Arc::clone(&store), "Hub".into())
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(reloaded.get().await, after_other);

        // 显式传空集合可撤销全部派工授权，且不影响 enabled_models。
        let (revoked, _) = reloaded
            .update(None, None, None, Some(BTreeMap::new()), None, None)
            .await
            .map_err(|err| err.to_string())?;
        assert!(revoked.delegated_models.is_empty());
        assert_eq!(revoked.enabled_models, after_other.enabled_models);

        let after_revoke = SettingsService::load(store, "Hub".into())
            .await
            .map_err(|err| err.to_string())?;
        assert!(after_revoke.get().await.delegated_models.is_empty());
        assert_eq!(
            after_revoke.get().await.enabled_models,
            after_other.enabled_models
        );
        Ok(())
    }
}
