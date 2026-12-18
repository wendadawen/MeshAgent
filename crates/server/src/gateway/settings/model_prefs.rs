//! 按 Hub 与 Agent 持久化的模型偏好读写与清洗逻辑（落盘于 `meta["model_prefs"]`）。

use std::collections::BTreeMap;

use mesh_protocol::{ModelPref, ModelPrefs, ProviderKind};

use super::{SettingsError, SettingsService};

pub(super) const MODEL_PREFS_KEY: &str = "model_prefs";

pub(super) fn load_model_prefs(raw: Option<String>) -> ModelPrefs {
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

/// 清洗模型 ID 映射（去首尾空白、去重并移除空数组厂商键）。
pub(super) fn clean_model_id_map(
    raw: BTreeMap<ProviderKind, Vec<String>>,
) -> BTreeMap<ProviderKind, Vec<String>> {
    raw.into_iter()
        .filter_map(|(provider, ids)| {
            let cleaned = crate::sessions::clean_model_ids(ids);
            (!cleaned.is_empty()).then_some((provider, cleaned))
        })
        .collect()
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
        hidden_models: clean_model_id_map(raw.hidden_models),
        pinned_models: clean_model_id_map(raw.pinned_models),
    }
}

/// 若补丁修改了隐藏/置顶列表，则更新 `model_prefs` 并返回序列化 JSON 供调用方随 `set_meta_batch` 原子落盘。
pub(super) fn apply_visibility_patch(
    next: &mut ModelPrefs,
    hidden_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
    pinned_models: Option<BTreeMap<ProviderKind, Vec<String>>>,
) -> Result<Option<String>, SettingsError> {
    if hidden_models.is_none() && pinned_models.is_none() {
        return Ok(None);
    }
    if let Some(map) = hidden_models {
        next.hidden_models = clean_model_id_map(map);
    }
    if let Some(map) = pinned_models {
        next.pinned_models = clean_model_id_map(map);
    }
    serde_json::to_string(next)
        .map(Some)
        .map_err(|err| SettingsError::Invalid(format!("模型偏好序列化失败: {err}")))
}

impl SettingsService {
    /// 记录某 Agent 最近一次用户显式确认的模型配置。
    /// 返回 `Ok(true)` 表示有变更并已落盘；返回 `Ok(false)` 表示与现有偏好一致，无需落盘或广播。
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
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::storage::{SqliteStore, Store};

    #[tokio::test]
    async fn model_prefs_load_legacy_persist_by_provider_and_survive_settings_update()
    -> Result<(), String> {
        let store: Arc<dyn Store> = Arc::new(
            SqliteStore::open_in_memory()
                .await
                .map_err(|err| err.to_string())?,
        );
        // 损坏的旧记录必须回落为空，不影响启动。
        store
            .set_meta(MODEL_PREFS_KEY, "{broken-json")
            .await
            .map_err(|err| err.to_string())?;
        let service = SettingsService::load(Arc::clone(&store), "Hub".into())
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(service.get().await.model_prefs, ModelPrefs::default());

        let claude_pref = ModelPref {
            model: "sonnet".into(),
            effort: Some("high".into()),
            fast: false,
            thinking: true,
            context_tier: Some("1m".into()),
        };
        assert!(
            service
                .record_model_pref(
                    ProviderKind::Claude,
                    ModelPref {
                        model: " sonnet ".into(),
                        effort: Some(" high ".into()),
                        fast: false,
                        thinking: true,
                        context_tier: Some(" 1M ".into()),
                    },
                )
                .await
                .map_err(|err| err.to_string())?
        );
        // 相同配置再次提交视为无变更，不重复写库。
        assert!(
            !service
                .record_model_pref(ProviderKind::Claude, claude_pref.clone())
                .await
                .map_err(|err| err.to_string())?
        );

        // 记录第二个 Agent 互不覆盖，仅切换 last_provider；非法空模型被拒绝且不改内存。
        assert!(
            service
                .record_model_pref(
                    ProviderKind::Codex,
                    ModelPref {
                        model: "gpt-5.4".into(),
                        effort: Some("  ".into()),
                        fast: true,
                        thinking: false,
                        context_tier: None,
                    },
                )
                .await
                .map_err(|err| err.to_string())?
        );
        assert!(
            service
                .record_model_pref(
                    ProviderKind::Agy,
                    ModelPref {
                        model: "   ".into(),
                        effort: None,
                        fast: false,
                        thinking: false,
                        context_tier: None,
                    },
                )
                .await
                .is_err()
        );

        let after_update = service
            .update(super::super::SettingsPatch {
                name: Some("新名称".into()),
                idle_minutes: Some(20),
                ..Default::default()
            })
            .await
            .map_err(|err| err.to_string())?
            .settings;
        let expected = ModelPrefs {
            last_provider: Some(ProviderKind::Codex),
            by_provider: BTreeMap::from([
                (ProviderKind::Claude, claude_pref),
                (
                    ProviderKind::Codex,
                    ModelPref {
                        model: "gpt-5.4".into(),
                        effort: None,
                        fast: true,
                        thinking: false,
                        context_tier: None,
                    },
                ),
            ]),
            hidden_models: BTreeMap::new(),
            pinned_models: BTreeMap::new(),
        };
        assert_eq!(after_update.model_prefs, expected);
        assert_eq!(
            SettingsService::load(Arc::clone(&store), "Hub".into())
                .await
                .map_err(|err| err.to_string())?
                .get()
                .await
                .model_prefs,
            expected
        );

        // 隐藏黑名单与置顶列表支持清洗、落盘，且后续 record_model_pref 绝不覆盖它们。
        let vis_updated = service
            .update(super::super::SettingsPatch {
                hidden_models: Some(BTreeMap::from([
                    (
                        ProviderKind::Claude,
                        vec![" haiku ".into(), "haiku".into(), "".into()],
                    ),
                    (ProviderKind::Agy, vec!["   ".into()]),
                ])),
                pinned_models: Some(BTreeMap::from([(
                    ProviderKind::Claude,
                    vec!["sonnet".into(), " opus ".into(), "sonnet".into()],
                )])),
                ..Default::default()
            })
            .await
            .map_err(|err| err.to_string())?
            .settings;
        assert_eq!(
            vis_updated.model_prefs.hidden_models,
            BTreeMap::from([(ProviderKind::Claude, vec!["haiku".to_owned()])])
        );
        assert_eq!(
            vis_updated.model_prefs.pinned_models,
            BTreeMap::from([(
                ProviderKind::Claude,
                vec!["sonnet".to_owned(), "opus".to_owned()]
            )])
        );
        let _ = service
            .record_model_pref(
                ProviderKind::Claude,
                ModelPref {
                    model: "opus".into(),
                    effort: None,
                    fast: false,
                    thinking: false,
                    context_tier: None,
                },
            )
            .await
            .map_err(|err| err.to_string())?;
        let reloaded = SettingsService::load(store, "Hub".into())
            .await
            .map_err(|err| err.to_string())?
            .get()
            .await
            .model_prefs;
        assert_eq!(
            reloaded.hidden_models.get(&ProviderKind::Claude),
            Some(&vec!["haiku".to_owned()])
        );
        assert_eq!(
            reloaded.pinned_models.get(&ProviderKind::Claude),
            Some(&vec!["sonnet".to_owned(), "opus".to_owned()])
        );
        Ok(())
    }
}
