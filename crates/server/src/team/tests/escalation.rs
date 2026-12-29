//! 兜底上报瞬时失败退避重试、停机态禁挂定时器与瞬时探测失败防误上报回归测试。

use std::time::Duration;

use mesh_protocol::{Event, PermissionMode, ProviderKind};

use super::{make_harness, spawn_mock_child, wait_question_request, wait_session_ev};
use crate::sessions::PendingCollabQuestion;
use crate::team::events_wake::{
    arm_escalation_timer_for_test, escalate_pending_questions,
    escalate_unauthorized_pending_questions, on_agent_switched,
};

#[tokio::test]
async fn escalation_timer_retries_after_transient_failure_and_cleans_notified() -> Result<(), String>
{
    let h = make_harness(Duration::from_millis(25)).await?;
    h.grant_mock_fast().await?;
    let parent = h.create_parent("重试父", PermissionMode::Auto).await?;
    let mut rx = h.hub.manager.subscribe();
    let (child_id, _) = spawn_mock_child(&h.coord, &parent.id, "重试子", "[ask_question]").await?;
    let q = wait_question_request(&mut rx, &child_id, Some(true)).await?;
    let q_key = (child_id.clone(), q.id.clone(), q.created_at);

    let item = PendingCollabQuestion {
        parent_id: parent.id.clone(),
        child_id: child_id.clone(),
        child_title: "重试子".into(),
        request_id: q.id.clone(),
        prompt: q
            .items
            .first()
            .map(|i| i.prompt.clone())
            .unwrap_or_default(),
        deferred: q.deferred,
        created_at: q.created_at,
    };
    {
        let mut qs = h.coord.questions.lock().await;
        qs.notified.insert(q_key.clone());
        qs.fail_escalate_remaining = 1;
    }
    arm_escalation_timer_for_test(&h.coord, &item).await;
    let initial_tok = h
        .coord
        .questions
        .lock()
        .await
        .armed
        .get(&q_key)
        .map(|(t, _)| *t)
        .ok_or("应已挂载初始定时器令牌")?;

    // 等待首次上报失败后重挂新一代定时器令牌，确认期间保留 `notified` 去重键。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let cur_tok = h
            .coord
            .questions
            .lock()
            .await
            .armed
            .get(&q_key)
            .map(|(t, _)| *t);
        if cur_tok.is_some_and(|t| t != initial_tok) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("首次上报失败后未见新一代退避定时器令牌".into());
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(h.coord.questions.lock().await.fail_escalate_remaining, 0);
    assert!(h.coord.questions.lock().await.notified.contains(&q_key));

    // 重试必须成功上报人工并同时清空 notified 与 armed。
    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &q.id),
    )
    .await?;
    let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let qs = h.coord.questions.lock().await;
        if !qs.notified.contains(&q_key) && !qs.armed.contains_key(&q_key) {
            break;
        }
        drop(qs);
        if tokio::time::Instant::now() >= cleanup_deadline {
            return Err("上报成功后去重键与定时器占位未清理".into());
        }
        tokio::task::yield_now().await;
    }
    h.coord.shutdown();
    h.hub.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn stopping_skips_arming_and_probe_failure_defers_unauthorized_escalation()
-> Result<(), String> {
    let h = make_harness(Duration::from_secs(90)).await?;
    h.grant_mock_fast().await?;
    let parent = h.create_parent("探测父", PermissionMode::Auto).await?;
    let mut rx = h.hub.manager.subscribe();
    let (child_id, _) = spawn_mock_child(&h.coord, &parent.id, "探测子", "[ask_question]").await?;
    let q = wait_question_request(&mut rx, &child_id, Some(true)).await?;
    let q_key = (child_id.clone(), q.id.clone(), q.created_at);

    // 1. 加入一个未注册厂商（Codex）触发 `delegated_models_with_probe_state` 返回 `probe_failed = true`，
    // 同时移除 Mock 授权：此时存在瞬时探测失败，两条路径均不得提前上报人工。
    let mut map = std::collections::BTreeMap::new();
    map.insert(ProviderKind::Codex, vec!["missing-model".into()]);
    h.hub.set_delegated(map).await?;
    escalate_unauthorized_pending_questions(&h.coord).await;
    on_agent_switched(&h.coord, &child_id).await;
    assert_eq!(
        h.hub
            .manager
            .list_collab_pending_questions(Some(&parent.id))
            .await
            .len(),
        1
    );

    // 2. 停机后 arm_escalation_timer 必须立即跳过，不预留定时器槽位。
    let item = PendingCollabQuestion {
        parent_id: parent.id.clone(),
        child_id: child_id.clone(),
        child_title: "探测子".into(),
        request_id: q.id.clone(),
        prompt: q
            .items
            .first()
            .map(|i| i.prompt.clone())
            .unwrap_or_default(),
        deferred: q.deferred,
        created_at: q.created_at,
    };
    h.coord.shutdown();
    arm_escalation_timer_for_test(&h.coord, &item).await;
    assert!(!h.coord.questions.lock().await.armed.contains_key(&q_key));

    h.hub.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn immediate_escalate_failure_rearms_backoff_timer_and_recovers() -> Result<(), String> {
    let h = make_harness(Duration::from_millis(25)).await?;
    h.grant_mock_fast().await?;
    let parent = h.create_parent("立即上报父", PermissionMode::Auto).await?;
    let mut rx = h.hub.manager.subscribe();
    let (child_id, _) =
        spawn_mock_child(&h.coord, &parent.id, "立即上报子", "[ask_question]").await?;
    let q = wait_question_request(&mut rx, &child_id, Some(true)).await?;
    let q_key = (child_id.clone(), q.id.clone(), q.created_at);

    h.coord.questions.lock().await.fail_escalate_remaining = 1;
    escalate_pending_questions(&h.coord, Some(&parent.id)).await;
    // 立即上报失败后必须已挂上退避重试定时器，不能丢成无人看管。
    assert!(h.coord.questions.lock().await.armed.contains_key(&q_key));
    assert_eq!(h.coord.questions.lock().await.fail_escalate_remaining, 0);

    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &q.id),
    )
    .await?;
    let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if !h.coord.questions.lock().await.armed.contains_key(&q_key) {
            break;
        }
        if tokio::time::Instant::now() >= cleanup_deadline {
            return Err("立即上报重试成功后定时器占位未清理".into());
        }
        tokio::task::yield_now().await;
    }
    h.coord.shutdown();
    h.hub.manager.shutdown_all().await;
    Ok(())
}
