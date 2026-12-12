//! 网关层模型偏好记录：仅在用户显式操作成功后落盘规范化配置并广播设置变更，写失败绝不影响主业务结果。

use mesh_protocol::{Event, HubScope, ModelPref, Session};

use crate::gateway::AppState;
use crate::gateway::settings::SettingsService;
use crate::sessions::SessionManager;

pub(super) async fn remember_session_model(state: &AppState, session: &Session) {
    record_and_broadcast(&state.settings, &state.sessions, session).await;
}

async fn record_and_broadcast(
    settings: &SettingsService,
    sessions: &SessionManager,
    session: &Session,
) {
    let pref = ModelPref {
        model: session.model.clone(),
        effort: session.effort.clone(),
        fast: session.fast,
        thinking: session.thinking,
        context_tier: session.context_tier.clone(),
    };
    match settings.record_model_pref(session.provider, pref).await {
        Ok(true) => {
            if let Err(err) = sessions
                .publish_global(Event::HubInvalidated {
                    scope: HubScope::Settings,
                })
                .await
            {
                tracing::warn!("广播模型偏好更新失败: {err}");
            }
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                provider = session.provider.as_str(),
                "保存模型偏好失败，已忽略以保持主业务结果: {err}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use mesh_protocol::{ModelPrefs, PermissionMode, ProviderKind};
    use mesh_providers::{MockDriver, ProviderRegistry};

    use super::*;
    use crate::sessions::CreateSessionParams;
    use crate::storage::{SqliteStore, Store};
    use crate::team::TeamCoordinator;

    fn has_settings_invalidation(
        rx: &mut tokio::sync::broadcast::Receiver<mesh_protocol::EventEnvelope>,
    ) -> bool {
        let mut seen = false;
        while let Ok(env) = rx.try_recv() {
            if matches!(
                env.event,
                Event::HubInvalidated {
                    scope: HubScope::Settings
                }
            ) {
                seen = true;
            }
        }
        seen
    }

    #[tokio::test]
    async fn record_failure_is_isolated_and_team_dispatch_does_not_overwrite_prefs()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("mesh-mp-router-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let store: Arc<dyn Store> = Arc::new(
            SqliteStore::open_in_memory()
                .await
                .map_err(|err| err.to_string())?,
        );
        store
            .set_meta(
                "delegated_models",
                &serde_json::to_string(&BTreeMap::from([(ProviderKind::Mock, vec!["mock-pro"])]))
                    .map_err(|err| err.to_string())?,
            )
            .await
            .map_err(|err| err.to_string())?;

        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(MockDriver::new()));
        let sessions = Arc::new(SessionManager::new(
            Arc::clone(&store),
            Arc::new(providers),
            dir.clone(),
        ));
        let settings = SettingsService::load(Arc::clone(&store), "Hub".into())
            .await
            .map_err(|err| err.to_string())?;
        let mut rx = sessions.subscribe();

        let parent = sessions
            .create_session(CreateSessionParams {
                provider: ProviderKind::Mock,
                model: Some("mock-fast".into()),
                effort: Some("low".into()),
                fast: true,
                thinking: false,
                context_tier: None,
                cwd: None,
                title: Some("主会话".into()),
                permission: Some(PermissionMode::Auto),
                roster: None,
            })
            .await
            .map_err(|err| err.to_string())?;
        let _ = has_settings_invalidation(&mut rx);

        // 1. 合法偏好落盘并广播 Settings；相同偏好重复提交不重复广播。
        record_and_broadcast(&settings, &sessions, &parent).await;
        assert!(has_settings_invalidation(&mut rx));
        record_and_broadcast(&settings, &sessions, &parent).await;
        assert!(!has_settings_invalidation(&mut rx));

        let expected = ModelPrefs {
            last_provider: Some(ProviderKind::Mock),
            by_provider: BTreeMap::from([(
                ProviderKind::Mock,
                ModelPref {
                    model: "mock-fast".into(),
                    effort: Some("low".into()),
                    fast: true,
                    thinking: false,
                    context_tier: None,
                },
            )]),
        };
        assert_eq!(settings.get().await.model_prefs, expected);

        // 2. 偏好写失败（空模型触发 SettingsError）静默降级：不抛错、不污染内存、不广播 Settings。
        let mut broken = parent.clone();
        broken.model = "   ".into();
        record_and_broadcast(&settings, &sessions, &broken).await;
        assert!(!has_settings_invalidation(&mut rx));
        assert_eq!(settings.get().await.model_prefs, expected);

        // 3. Agent 自动派工（mesh_team_spawn_child 到不同模型 mock-pro）绝不覆盖人的偏好。
        let team = TeamCoordinator::start(Arc::clone(&sessions), dir.clone())
            .await
            .map_err(|err| err.to_string())?;
        let _ = team.refresh_delegation().await;
        let spawned = team
            .call_tool(
                &parent.id,
                "mesh_team_spawn_child",
                &serde_json::json!({
                    "provider": "mock",
                    "model": "mock-pro",
                    "title": "自动派工",
                    "task": "ping"
                }),
            )
            .await
            .map_err(|err| format!("自动派工失败: {err}"))?;
        let parsed: serde_json::Value =
            serde_json::from_str(&spawned).map_err(|err| err.to_string())?;
        assert!(parsed.get("child_id").and_then(|v| v.as_str()).is_some());
        assert_eq!(settings.get().await.model_prefs, expected);
        assert_eq!(
            SettingsService::load(store, "Hub".into())
                .await
                .map_err(|err| err.to_string())?
                .get()
                .await
                .model_prefs,
            expected
        );

        team.shutdown_handle().notify_waiters();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
