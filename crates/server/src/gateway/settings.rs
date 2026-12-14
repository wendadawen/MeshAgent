//! Hub 可调设置（名称、空闲休眠、启用/派工模型、自动压缩、内置浏览器 MCP 与中继）：落盘到 meta 表，修改后即时生效。

mod model_prefs;

use std::collections::BTreeMap;
use std::sync::Arc;

use mesh_protocol::{HubSettings, ProviderKind};
use mesh_providers::normalize_auto_compact;
use mesh_transport::{sanitize_relay_url_for_pairing, validate_relay_url};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock, watch};

use crate::gateway::AppState;
use crate::sessions::{
    DEFAULT_IDLE_MINUTES, DELEGATED_MODELS_KEY, SessionManager, clean_delegated_models,
};
use crate::storage::{Store, StoreError};

const NAME_KEY: &str = "hub_name";
const IDLE_KEY: &str = "idle_minutes";
const ENABLED_MODELS_KEY: &str = "enabled_models";
const RELAY_URL_KEY: &str = "hub_relay_url";
const AUTO_COMPACT_KEY: &str = "hub_auto_compact";
const BROWSER_MCP_KEY: &str = "browser_mcp_enabled";
const NAME_MAX_CHARS: usize = 32;
const IDLE_MAX_MINUTES: u32 = 24 * 60;

impl crate::ServerConfig {
    /// 启动参数与运行时改名共用同一套名称规则。
    pub fn normalize_node_name(raw: &str) -> Result<String, String> {
        let name = raw.trim();
        if name.is_empty() || name.chars().count() > NAME_MAX_CHARS {
            return Err(format!("名称需为 1–{NAME_MAX_CHARS} 个字符"));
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
    pub enabled_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    pub delegated_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    pub relay_url: Option<String>,
    pub auto_compact: Option<BTreeMap<ProviderKind, String>>,
    pub browser_mcp_enabled: Option<bool>,
}

struct UpdateOutcome {
    settings: HubSettings,
    changed_auto_compact: Vec<ProviderKind>,
    browser_mcp_changed: bool,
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
        let browser_mcp_enabled = store
            .get_meta(BROWSER_MCP_KEY)
            .await?
            .map(|raw| {
                let t = raw.trim();
                t != "0" && !t.eq_ignore_ascii_case("false")
            })
            .unwrap_or(true);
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
        if let Some(map) = patch.enabled_models {
            next.enabled_models = clean_enabled_models(map);
        }
        if let Some(map) = patch.delegated_models {
            next.delegated_models = clean_delegated_models(map);
        }
        if let Some(raw_relay) = patch.relay_url {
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
        if let Some(map) = patch.auto_compact {
            next.auto_compact = clean_auto_compact(map)?;
        }
        if let Some(enabled) = patch.browser_mcp_enabled {
            next.browser_mcp_enabled = enabled;
        }
        let changed_auto_compact = diff_auto_compact(&prev.auto_compact, &next.auto_compact);
        let browser_mcp_changed = prev.browser_mcp_enabled != next.browser_mcp_enabled;
        let idle_str = next.idle_minutes.to_string();
        let encoded_models = serde_json::to_string(&next.enabled_models)
            .map_err(|err| SettingsError::Invalid(format!("模型列表序列化失败: {err}")))?;
        let encoded_delegated = serde_json::to_string(&next.delegated_models)
            .map_err(|err| SettingsError::Invalid(format!("派工授权列表序列化失败: {err}")))?;
        let encoded_auto_compact = serde_json::to_string(&next.auto_compact)
            .map_err(|err| SettingsError::Invalid(format!("自动压缩策略序列化失败: {err}")))?;
        let relay_str = next.relay_url.as_deref().unwrap_or("");
        let browser_str = if next.browser_mcp_enabled { "1" } else { "0" };
        self.store
            .set_meta_batch(&[
                (NAME_KEY, &next.name),
                (IDLE_KEY, &idle_str),
                (ENABLED_MODELS_KEY, &encoded_models),
                (DELEGATED_MODELS_KEY, &encoded_delegated),
                (RELAY_URL_KEY, relay_str),
                (AUTO_COMPACT_KEY, &encoded_auto_compact),
                (BROWSER_MCP_KEY, browser_str),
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
        Ok(UpdateOutcome {
            settings: next,
            changed_auto_compact,
            browser_mcp_changed,
        })
    }
}

/// 去除模型 ID 首尾空白与重复项，保持原有顺序（空列表保留，用于区分“显式清空”与“未配置”）。
fn clean_enabled_models(
    raw: BTreeMap<ProviderKind, Vec<String>>,
) -> BTreeMap<ProviderKind, Vec<String>> {
    raw.into_iter()
        .map(|(provider, ids)| (provider, crate::sessions::clean_model_ids(ids)))
        .collect()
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

/// 按提交顺序发布所有设置副本，再回收需要重载的空闲驱动。
pub(crate) async fn apply(
    state: &AppState,
    patch: SettingsPatch,
) -> Result<HubSettings, SettingsError> {
    let publish = state.settings.update_lock.lock().await;
    let renamed = patch.name.is_some();
    let UpdateOutcome {
        settings,
        changed_auto_compact,
        browser_mcp_changed,
    } = state.settings.update(patch).await?;
    sync_sessions(&state.sessions, &settings).await;
    if renamed && let Err(err) = state.discovery.write(&settings.name).await {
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
    async fn concurrent_renames_publish_discovery_in_commit_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, state) = crate::gateway::tests::test_app_state().await?;
        let mut committed = state.settings.subscribe_relay();
        let blocked = state.discovery.write_lock.lock().await;
        let first = apply(
            &state,
            SettingsPatch {
                name: Some("先提交".into()),
                relay_url: Some("wss://relay.example.com".into()),
                ..Default::default()
            },
        );
        let second = async {
            committed.changed().await?;
            // 发现文件被阻塞时仍能读最新快照，但不允许另一个写请求越过发布屏障。
            assert_eq!(state.settings.get().await.name, "先提交");
            assert!(state.settings.update_lock.try_lock().is_err());
            let next = apply(
                &state,
                SettingsPatch {
                    name: Some("后提交".into()),
                    ..Default::default()
                },
            );
            let (result, ()) = tokio::join!(biased; next, async { drop(blocked) });
            Ok::<_, Box<dyn std::error::Error>>(result?)
        };
        let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(first, second)
        })
        .await?;
        assert_eq!(a?.name, "先提交");
        assert_eq!(b?.name, "后提交");
        let path = &state.discovery.path;
        let file: serde_json::Value = serde_json::from_slice(&tokio::fs::read(path).await?)?;
        assert_eq!(file["node_name"], "后提交");
        assert_eq!(state.settings.get().await.name, "后提交");
        assert_eq!(
            state.store.get_meta(NAME_KEY).await?.as_deref(),
            Some("后提交")
        );
        Ok(())
    }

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
        assert!(initial.browser_mcp_enabled);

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
        let outcome = service
            .update(SettingsPatch {
                name: Some("  工作站 ".into()),
                idle_minutes: Some(0),
                enabled_models: Some(models),
                relay_url: Some("wss://relay.example.com".into()),
                auto_compact: Some(auto_compact),
                browser_mcp_enabled: Some(false),
                ..Default::default()
            })
            .await
            .map_err(|err| err.to_string())?;
        let updated = outcome.settings;
        assert_eq!(updated.name, "工作站");
        assert_eq!(updated.idle_minutes, 0);
        assert!(!updated.browser_mcp_enabled);
        assert!(outcome.browser_mcp_changed);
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
        assert_eq!(outcome.changed_auto_compact.len(), 2);

        for invalid in [
            SettingsPatch {
                auto_compact: Some(BTreeMap::from([(ProviderKind::Agy, "80%".into())])),
                ..Default::default()
            },
            SettingsPatch {
                name: Some("   ".into()),
                ..Default::default()
            },
            SettingsPatch {
                idle_minutes: Some(IDLE_MAX_MINUTES + 1),
                ..Default::default()
            },
            SettingsPatch {
                relay_url: Some("https://invalid".into()),
                ..Default::default()
            },
            SettingsPatch {
                auto_compact: Some(BTreeMap::from([(ProviderKind::Agy, "off".into())])),
                ..Default::default()
            },
            SettingsPatch {
                auto_compact: Some(BTreeMap::from([(ProviderKind::Cursor, "85%".into())])),
                ..Default::default()
            },
        ] {
            assert!(service.update(invalid).await.is_err());
        }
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
        let granted = service
            .update(SettingsPatch {
                delegated_models: Some(BTreeMap::from([
                    (
                        ProviderKind::Codex,
                        vec![" gpt-5.4 ".into(), "gpt-5.4".into(), "  ".into()],
                    ),
                    (ProviderKind::Cursor, vec![" ".into()]),
                ])),
                ..Default::default()
            })
            .await
            .map_err(|err| err.to_string())?
            .settings;
        assert_eq!(
            granted.delegated_models,
            BTreeMap::from([(ProviderKind::Codex, vec!["gpt-5.4".to_string()])])
        );
        assert_eq!(granted.enabled_models, initial.enabled_models);

        // 更新其他字段（delegated_models = None）不能重置既有授权。
        let after_other = service
            .update(SettingsPatch {
                name: Some("新名称".into()),
                idle_minutes: Some(30),
                enabled_models: Some(BTreeMap::from([(
                    ProviderKind::Claude,
                    vec!["opus".into()],
                )])),
                ..Default::default()
            })
            .await
            .map_err(|err| err.to_string())?
            .settings;
        assert_eq!(after_other.delegated_models, granted.delegated_models);
        assert_eq!(
            after_other.enabled_models,
            BTreeMap::from([(ProviderKind::Claude, vec!["opus".to_string()])])
        );

        // 同次请求其它字段校验失败时，不能静默变更授权。
        assert!(
            service
                .update(SettingsPatch {
                    name: Some("   ".into()),
                    delegated_models: Some(BTreeMap::from([(
                        ProviderKind::Claude,
                        vec!["sonnet".into()],
                    )])),
                    ..Default::default()
                })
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
        let revoked = reloaded
            .update(SettingsPatch {
                delegated_models: Some(BTreeMap::new()),
                ..Default::default()
            })
            .await
            .map_err(|err| err.to_string())?
            .settings;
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
