use std::collections::BTreeMap;

use mesh_protocol::{
    Command, ErrorCode, Event, HubScope, ModelPref, ModelPrefs, ProviderKind, Reply, RpcResult,
};

use super::{dispatch, remember_session_model};
use crate::gateway::auth::Principal;
use crate::gateway::settings::SettingsService;
use crate::gateway::tests::{new_test_child, new_test_session, pair_link, test_app_state};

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
async fn lightweight_routes_are_authenticated_and_read_only()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;
    let before = state.store.latest_seq().await?;
    let call = |principal, cmd| dispatch(&state, uuid::Uuid::nil(), principal, "local", cmd);
    assert!(
        matches!(call(None, Command::ListPending).await, RpcResult::Err(e) if e.code == ErrorCode::Unauthorized)
    );
    assert!(
        matches!(call(Some(&principal), Command::ListPending).await, RpcResult::Ok(r) if matches!(*r, Reply::Pending { .. }))
    );
    let snapshot = |id| Command::GetCollabSnapshot { parent_id: id };
    assert!(
        matches!(call(Some(&principal), snapshot(parent.id)).await, RpcResult::Ok(r) if matches!(r.as_ref(), Reply::CollabSnapshot { collab } if collab.len() == 1 && collab[0].child_id == child.id))
    );
    assert!(matches!(
        call(Some(&principal), snapshot(child.id)).await,
        RpcResult::Err(_)
    ));
    assert_eq!(before, state.store.latest_seq().await?);
    Ok(())
}

#[tokio::test]
async fn record_failure_is_isolated_and_team_dispatch_does_not_overwrite_prefs()
-> Result<(), Box<dyn std::error::Error>> {
    let (_dir, state) = test_app_state().await?;
    state
        .sessions
        .set_delegated_models(BTreeMap::from([(
            ProviderKind::Mock,
            vec!["mock-fast".into()],
        )]))
        .await;
    let mut rx = state.sessions.subscribe();
    let mut parent = new_test_session(&state).await;
    parent.effort = Some("low".into());
    parent.fast = true;
    let _ = has_settings_invalidation(&mut rx);

    // 1. 合法偏好落盘并广播 Settings；相同偏好重复提交不重复广播。
    remember_session_model(&state, &parent).await;
    assert!(has_settings_invalidation(&mut rx));
    remember_session_model(&state, &parent).await;
    assert!(!has_settings_invalidation(&mut rx));

    let expected = ModelPrefs {
        last_provider: Some(ProviderKind::Mock),
        by_provider: BTreeMap::from([(
            ProviderKind::Mock,
            ModelPref {
                model: parent.model.clone(),
                effort: Some("low".into()),
                fast: true,
                thinking: false,
                context_tier: None,
            },
        )]),
        hidden_models: BTreeMap::new(),
        pinned_models: BTreeMap::new(),
    };
    assert_eq!(state.settings.get().await.model_prefs, expected);

    // 2. 偏好写失败（空模型）静默降级：不抛错、不污染内存、不广播 Settings。
    let mut broken = parent.clone();
    broken.model = "   ".into();
    remember_session_model(&state, &broken).await;
    assert!(!has_settings_invalidation(&mut rx));
    assert_eq!(state.settings.get().await.model_prefs, expected);

    // 3. 协作子会话创建与派发绝不覆盖人的偏好。
    let child = new_test_child(&state, &parent.id).await;
    state
        .sessions
        .dispatch_collab_turn(&parent.id, &child.id, uuid::Uuid::new_v4(), "ping")
        .await?;
    assert_eq!(state.settings.get().await.model_prefs, expected);
    assert_eq!(
        SettingsService::load(state.store.clone(), "Hub".into())
            .await?
            .get()
            .await
            .model_prefs,
        expected
    );
    Ok(())
}
