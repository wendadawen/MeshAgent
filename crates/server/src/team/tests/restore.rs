use std::time::Duration;

use super::question_lifecycle::scripted_mock_driver;
use super::*;
use crate::sessions::test_support::TestResult;
use crate::team::events_wake::sync_parent;

#[tokio::test]
async fn revoked_child_never_wakes_parent_with_other_models_enabled() -> TestResult {
    let hub = TestHub::with_drivers("revoked", vec![Arc::new(MockDriver::new())]).await?;
    let coord = make_manual_coordinator(&hub).await?;
    let pid = hub
        .create_session(
            ProviderKind::Mock,
            Some("mock-fast"),
            None,
            Some(PermissionMode::Auto),
        )
        .await?
        .id;
    let mut rx = hub.manager.subscribe();
    let (cid, _) = spawn_mock_child(&coord, &pid, "子", "[ask_question]").await?;
    wait_question_request(&mut rx, &cid, Some(true)).await?;
    hub.set_delegated(mock_delegation_map(&["mock-pro"]))
        .await?;
    sync_parent(&coord, &pid).await;
    assert_eq!(count_system_turns(&hub.manager, &pid).await?, 0);
    assert_eq!(
        hub.manager
            .list_collab_pending_questions_for_child(&cid)
            .await
            .len(),
        1,
        "交不了父会话的提问留着等超时代答"
    );
    Ok(())
}

#[tokio::test]
async fn startup_restores_pending_questions_and_undelivered_results() -> TestResult {
    let hub = TestHub::with_drivers(
        "restart",
        vec![scripted_mock_driver(Arc::new(Notify::new()))],
    )
    .await?;
    let coord = make_manual_coordinator(&hub).await?;
    let pid = hub
        .create_session(
            ProviderKind::Mock,
            Some("mock-fast"),
            None,
            Some(PermissionMode::Auto),
        )
        .await?
        .id;
    let mut rx = hub.manager.subscribe();
    let (cid, tid) = spawn_mock_child(&coord, &pid, "待答", "[deferred_question]").await?;
    wait_turn_ok(&mut rx, &cid, &tid).await?;
    let (second, tid) = spawn_mock_child(&coord, &pid, "完成", "结论").await?;
    wait_turn_ok(&mut rx, &second, &tid).await?;
    coord.shutdown();
    hub.manager.shutdown_all().await;
    hub.store
        .reset_busy_sessions(crate::util::now_ms(), &[])
        .await?;
    let manager = Arc::new(SessionManager::new(
        hub.store.clone(),
        hub.providers.clone(),
        hub.data_dir.clone(),
    ));
    let new_coord = TeamCoordinator::start(manager.clone(), hub.data_dir.clone()).await?;
    manager
        .set_extra_mcp_provider(new_coord.extra_mcp_provider())
        .await;
    let mut rx = manager.subscribe();
    new_coord.restore().await;
    tokio::time::timeout(Duration::from_secs(2), wait_turn_done(&mut rx, &pid, false)).await??;
    wait_turn_done(&mut rx, &pid, false).await?;
    assert_eq!(
        manager
            .list_collab_pending_questions_for_child(&cid)
            .await
            .len(),
        1,
        "重启后提问仍归主会话"
    );
    assert!(manager.list_pending().await.1.is_empty());
    assert!(
        manager
            .list_collab_turns(&pid, None, true)
            .await?
            .is_empty()
    );
    // 提问与未投递成果各唤醒一次。
    assert_eq!(count_system_turns(&manager, &pid).await?, 2);
    new_coord.shutdown();
    manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn orphan_cleanup_never_interrupts_accepted_human_chat() -> TestResult {
    let hub = TestHub::with_mock("orphan").await?;
    let coord = make_manual_coordinator(&hub).await?;
    let pid = hub
        .create_session(
            ProviderKind::Mock,
            Some("mock-fast"),
            None,
            Some(PermissionMode::Auto),
        )
        .await?
        .id;
    let slot = hub.manager.reserve_dispatch_slot(&pid, "preparing").await?;
    let child = hub
        .manager
        .create_child_session(crate::sessions::CreateChildParams {
            id: "preparing".into(),
            parent_id: pid.clone(),
            title: "准备中".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: hub.cwd(),
            permission: PermissionMode::Auto,
        })
        .await?;
    let mut rx = hub.manager.subscribe();
    hub.manager
        .send_message(&child.id, "[ask_question]", vec![], false)
        .await?;
    let q = wait_question_request(&mut rx, &child.id, Some(false)).await?;
    assert!(hub.manager.dispatch_spawn(slot, "任务").await.is_err());
    crate::team::validate::archive_failed_child(&coord, &pid, &child.id).await;
    assert!(!hub.manager.get_session(&child.id).await?.archived);
    hub.manager
        .respond_question(&child.id, &q.id, "方案A")
        .await?;
    wait_turn_done(&mut rx, &child.id, false).await?;
    crate::team::validate::archive_failed_child(&coord, &pid, &child.id).await;
    assert!(!hub.manager.get_session(&child.id).await?.archived);
    Ok(())
}

#[tokio::test]
async fn dropping_manual_coordinator_releases_sessions() -> TestResult {
    let hub = TestHub::with_mock("weak").await?;
    let coord = make_manual_coordinator(&hub).await?;
    let weak = Arc::downgrade(&coord);
    let sessions = Arc::downgrade(&hub.manager);
    coord.shutdown();
    hub.manager.shutdown_all().await;
    drop(coord);
    drop(hub);
    assert!(weak.upgrade().is_none() && sessions.upgrade().is_none());
    Ok(())
}
