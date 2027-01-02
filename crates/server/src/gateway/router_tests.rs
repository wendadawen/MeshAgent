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
        matches!(call(Some(&principal), snapshot(parent.id.clone())).await, RpcResult::Ok(r) if matches!(r.as_ref(), Reply::CollabSnapshot { collab } if collab.len() == 1 && collab[0].child_id == child.id))
    );
    assert!(matches!(
        call(Some(&principal), snapshot(child.id)).await,
        RpcResult::Err(_)
    ));
    // SetFocus 仅允许由连接主循环按序处理，误调 router::dispatch 必须显式返回 Unsupported。
    assert!(matches!(
        call(
            Some(&principal),
            Command::SetFocus {
                session_id: Some(parent.id.clone()),
                active: true,
                desktop: false,
                stream: mesh_protocol::StreamFilter::All,
            }
        )
        .await,
        RpcResult::Err(e) if e.code == ErrorCode::Unsupported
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

#[tokio::test]
async fn archive_revokes_parent_and_child_bg_tokens_and_settings_sync_cache() -> Result<(), String>
{
    use std::path::PathBuf;

    let (dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };

    // 1. UpdateHubSettings 同步 delegated_models 内存缓存与 browser_mcp_enabled 开关。
    let updated = dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::UpdateHubSettings {
            name: None,
            idle_minutes: None,
            delegated_models: Some(BTreeMap::from([(
                ProviderKind::Mock,
                vec!["mock-fast".into()],
            )])),
            max_running_children: None,
            relay_url: None,
            auto_compact: None,
            claude_cache_ttl: None,
            browser_mcp_enabled: Some(false),
            hidden_models: None,
            pinned_models: None,
        },
    )
    .await;
    assert!(matches!(
        updated,
        RpcResult::Ok(ref r) if matches!(r.as_ref(), Reply::HubSettings(s) if !s.browser_mcp_enabled)
    ));
    let delegated = state
        .sessions
        .delegated_models()
        .await
        .map_err(|e| e.to_string())?;
    assert!(delegated.contains_key(&ProviderKind::Mock));

    // 2. 归档根会话时同步吊销父/子会话的 bg-tokens 私有凭据文件。
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;

    let token_path = |sid: &str| -> Result<PathBuf, String> {
        let server = state
            .bg_mcp
            .mcp_for_session(sid, dir.path.clone())
            .ok_or("签发 bg_mcp 令牌失败")?;
        let pair = server
            .args
            .windows(2)
            .find(|w| w[0] == "--token-file")
            .ok_or("缺少 --token-file")?;
        Ok(PathBuf::from(&pair[1]))
    };
    let parent_token = token_path(&parent.id)?;
    let child_token = token_path(&child.id)?;
    assert!(parent_token.exists() && child_token.exists());

    let archived = dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::ArchiveSession {
            session_id: parent.id.clone(),
            archived: true,
        },
    )
    .await;
    assert!(matches!(archived, RpcResult::Ok(_)));
    assert!(!parent_token.exists(), "归档后父会话 bg 令牌文件必须被回收");
    assert!(!child_token.exists(), "归档后子会话 bg 令牌文件必须被回收");
    Ok(())
}

#[tokio::test]
async fn archive_cleanup_survives_dropped_caller_and_partial_failure() {
    use std::time::Duration;

    let (_dir, state) = test_app_state().await.unwrap();
    let session = new_test_session(&state).await;
    let sid = &session.id;
    let schedule = || {
        state
            .bg_tasks
            .schedule_timer(sid, None, 3600, "稍后通知".into())
    };
    schedule().await.unwrap();
    crate::gateway::workspace::cleanup_if_archived(&state, sid).await;
    assert_eq!(
        state.bg_tasks.list(sid).await.len(),
        1,
        "未提交时不能误清理"
    );
    let mut events = state.ephemeral_tx.subscribe();
    // 模拟连接的取消分支丢弃正在等待的归档任务句柄。
    drop(super::spawn_archive(state.clone(), None, sid.clone(), true));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let env = events.recv().await.unwrap();
            if env.session_id.as_ref() == Some(sid) && matches!(env.event, Event::BgTasksChanged) {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(
        state
            .store
            .get_session(sid)
            .await
            .unwrap()
            .unwrap()
            .archived
    );
    assert!(state.bg_tasks.list(sid).await.is_empty());
    // 已归档会话必须拒绝晚到后台任务；重复清理无害。
    assert!(schedule().await.is_err());
    state.bg_tasks.reopen_session(sid);
    schedule().await.unwrap();
    crate::gateway::workspace::cleanup_if_archived(&state, sid).await;
    crate::gateway::workspace::cleanup_if_archived(&state, sid).await;
    assert!(state.bg_tasks.list(sid).await.is_empty());
}

#[tokio::test]
async fn collab_snapshot_and_session_detail_populate_child_active_bg_tasks() -> Result<(), String> {
    let (_dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };
    let parent = new_test_session(&state).await;
    let child_active = new_test_child(&state, &parent.id).await;
    let child_idle = new_test_child(&state, &parent.id).await;

    let timer = state
        .bg_tasks
        .schedule_timer(
            &child_active.id,
            Some("巡检".into()),
            3600,
            "稍后汇报".into(),
        )
        .await
        .map_err(|e| e.to_string())?;

    let read_counts = |collab: &[mesh_protocol::CollabChild]| -> (u32, u32) {
        let a = collab
            .iter()
            .find(|c| c.child_id == child_active.id)
            .map(|c| c.active_bg_tasks)
            .unwrap_or(99);
        let b = collab
            .iter()
            .find(|c| c.child_id == child_idle.id)
            .map(|c| c.active_bg_tasks)
            .unwrap_or(99);
        (a, b)
    };

    match dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::GetCollabSnapshot {
            parent_id: parent.id.clone(),
        },
    )
    .await
    {
        RpcResult::Ok(reply) => match *reply {
            Reply::CollabSnapshot { collab } => assert_eq!(read_counts(&collab), (1, 0)),
            other => return Err(format!("预期 CollabSnapshot，实际 {other:?}")),
        },
        other => return Err(format!("GetCollabSnapshot 失败: {other:?}")),
    }

    match dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::GetSession {
            session_id: parent.id.clone(),
            limit: None,
        },
    )
    .await
    {
        RpcResult::Ok(reply) => match *reply {
            Reply::SessionDetail { collab, .. } => assert_eq!(read_counts(&collab), (1, 0)),
            other => return Err(format!("预期 SessionDetail，实际 {other:?}")),
        },
        other => return Err(format!("GetSession 失败: {other:?}")),
    }

    state
        .bg_tasks
        .stop(&child_active.id, &timer.id)
        .await
        .map_err(|e| e.to_string())?;
    match dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::GetCollabSnapshot {
            parent_id: parent.id.clone(),
        },
    )
    .await
    {
        RpcResult::Ok(reply) => match *reply {
            Reply::CollabSnapshot { collab } => assert_eq!(read_counts(&collab), (0, 0)),
            other => return Err(format!("预期停止后 CollabSnapshot，实际 {other:?}")),
        },
        other => return Err(format!("停止后 GetCollabSnapshot 失败: {other:?}")),
    }
    state.bg_tasks.shutdown().await;
    Ok(())
}

/// 子会话值守定时器或后台命令时，不打开父会话也能从会话列表和推送里看到；结束后随即归零。
#[tokio::test]
async fn background_load_is_carried_by_the_session_itself() -> Result<(), String> {
    let (dir, state) = test_app_state().await?;
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;
    let mut events = state.sessions.subscribe();
    let mut next = async |want: (u32, u32)| {
        crate::gateway::tests::within(async {
            loop {
                if let Ok(env) = events.recv().await
                    && let Event::SessionUpdated { session } = env.event
                    && session.id == child.id
                    && (session.active_bg_tasks, session.running_commands) == want
                {
                    break;
                }
            }
        })
        .await;
    };
    let listed = async || {
        let all = state.sessions.list_sessions(true).await.unwrap_or_default();
        let found = all.iter().find(|s| s.id == child.id);
        found.map(|s| (s.active_bg_tasks, s.running_commands))
    };
    let timer = state
        .bg_tasks
        .schedule_timer(&child.id, None, 3600, "稍后汇报".into())
        .await
        .map_err(|e| e.to_string())?;
    next((1, 0)).await;
    assert_eq!(listed().await, Some((1, 0)));
    let command = state
        .bg_tasks
        .spawn_command(&child.id, dir.path.clone(), None, "sleep 600".into(), false)
        .await
        .map_err(|e| e.to_string())?;
    next((2, 1)).await;
    assert_eq!(listed().await, Some((2, 1)));
    for id in [&command.id, &timer.id] {
        state
            .bg_tasks
            .stop(&child.id, id)
            .await
            .map_err(|e| e.to_string())?;
    }
    next((0, 0)).await;
    assert_eq!(listed().await, Some((0, 0)));
    state.bg_tasks.shutdown().await;
    Ok(())
}
