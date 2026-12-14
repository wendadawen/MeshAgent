//! 子会话异步提问（`deferred: true`，Codex / ACP）父代答与人工接手边界回归。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mesh_protocol::{CollabTurnStatus, Event, ProviderKind};
use uuid::Uuid;

use super::{
    TestResult, create_parent_and_child, set_delegated, setup, wait_event, wait_turn_finished,
};

#[tokio::test]
async fn parent_answering_deferred_question_starts_tracked_collab_turn() -> TestResult {
    let h = setup().await?;
    h.manager
        .set_extra_mcp_provider(Arc::new(|_, _, _| Vec::new()))
        .await;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "异步提问子").await?;
    let mut rx = h.manager.subscribe();

    // 1. 第 1 轮触发异步提问（Codex / ACP 模式）：保持 awaiting_parent，禁止跳过提问直接续派。
    let t1 = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t1, "[DEFERRED_Q]")
        .await?;
    let q1 = wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::QuestionRequested { .. })
    })
    .await?;
    assert!(matches!(
        q1.event,
        Event::QuestionRequested { ref request } if request.deferred && request.awaiting_parent
    ));
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t1.to_string() && turn.status == CollabTurnStatus::Done
        )
    })
    .await?;
    assert!(
        h.manager
            .dispatch_collab_turn(&parent_id, &child_id, Uuid::new_v4(), "skip-q")
            .await
            .is_err()
    );
    assert_eq!(
        h.manager
            .mark_collab_turns_handled(&parent_id, &[t1.to_string()])
            .await?,
        1
    );

    assert_eq!(
        h.manager
            .list_collab_pending_questions(Some(&parent_id))
            .await
            .into_iter()
            .filter(|q| q.child_id == child_id)
            .map(|q| q.request_id)
            .collect::<Vec<_>>(),
        ["q-def"]
    );
    assert!(
        h.manager
            .list_collab_pending_questions(Some("other"))
            .await
            .is_empty()
    );

    // 2. 父代答异步提问后若再发异步提问：必须以新协作轮次运行，保留 awaiting_parent 并落盘第 2 轮。
    h.manager
        .respond_owned_child_question(&parent_id, &child_id, "q-def", "[DEFERRED_Q]")
        .await?;
    let q2 = wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::QuestionRequested { .. })
    })
    .await?;
    assert!(matches!(
        q2.event,
        Event::QuestionRequested { ref request } if request.deferred && request.awaiting_parent
    ));
    let r2_ev = wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.round == 2 && turn.status == CollabTurnStatus::Done
        )
    })
    .await?;
    let Event::CollabTurnUpdated { turn: r2 } = r2_ev.event else {
        return Err("预期第 2 轮 CollabTurnUpdated".into());
    };
    assert_eq!(
        h.manager
            .mark_collab_turns_handled(&parent_id, &[r2.turn_id])
            .await?,
        1
    );

    // 3. 驱动重建失败时不得提前丢弃待回答提问；恢复后父代答完成可被按轮读取与合并续跑承接。
    if let Some(live) = h.manager.lives.lock().await.get(&child_id).cloned() {
        let _ = live.force_stop().await;
    }
    h.fail_open.store(true, Ordering::SeqCst);
    assert!(
        h.manager
            .respond_owned_child_question(&parent_id, &child_id, "q-def", "plan-b-done")
            .await
            .is_err()
    );
    assert!(
        h.manager
            .get_session_detail(&child_id, None, None)
            .await?
            .pending_questions
            .iter()
            .any(|q| q.id == "q-def")
    );
    h.fail_open.store(false, Ordering::SeqCst);

    h.manager
        .respond_owned_child_question(&parent_id, &child_id, "q-def", "plan-b-done")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.round == 3 && turn.status == CollabTurnStatus::Done
        )
    })
    .await?;
    let read = h
        .manager
        .read_collab_turn(&parent_id, &child_id, None, None)
        .await?;
    assert_eq!(
        (read.turn.round, read.text.as_str()),
        (3, "out:plan-b-done")
    );
    assert_eq!(read.turn.handled_at, None);
    let children = h.manager.list_collab_children(&parent_id).await?;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].turns.len(), 3);
    let consumed = h
        .manager
        .try_collab_continue_batch(&parent_id, |items| {
            let ids: Vec<String> = items.iter().map(|i| i.turn.turn_id.clone()).collect();
            (format!("wake:{}", ids.join(",")), ids)
        })
        .await?;
    assert_eq!(consumed.len(), 1);
    assert_eq!(consumed[0].round, 3);
    wait_turn_finished(&mut rx, &parent_id, None).await?;

    // 4. 提问上报给人后由人工回答：走普通用户直聊，不伪造父派发协作轮次。
    let t4 = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, t4, "[DEFERRED_Q]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::CollabTurnUpdated { turn }
                if turn.turn_id == t4.to_string() && turn.status == CollabTurnStatus::Done
        )
    })
    .await?;
    // 权威只读查询在升级前可直接看到该待父处理提问；升级后不再出现在待父列表。
    let before_esc = h
        .manager
        .list_collab_pending_questions(Some(&parent_id))
        .await;
    assert_eq!(before_esc.len(), 1);
    assert_eq!(before_esc[0].child_id, child_id);
    assert_eq!(before_esc[0].request_id, "q-def");
    assert!(before_esc[0].deferred);
    assert_eq!(
        h.manager.list_collab_pending_questions(None).await,
        before_esc
    );
    assert!(
        h.manager
            .escalate_owned_child_request(&parent_id, &child_id, "q-def")
            .await?
    );
    assert!(
        h.manager
            .list_collab_pending_questions(Some(&parent_id))
            .await
            .is_empty()
    );
    h.manager
        .respond_question(&child_id, "q-def", "HUMAN_DIRECT_ANSWER")
        .await?;
    wait_turn_finished(&mut rx, &child_id, None).await?;
    let turns = h
        .manager
        .list_collab_turns(&parent_id, Some(&child_id), false)
        .await?;
    assert_eq!(turns.len(), 4);
    let latest = h
        .manager
        .read_collab_turn(&parent_id, &child_id, None, None)
        .await?;
    assert_eq!(latest.turn.turn_id, t4.to_string());
    assert!(!latest.text.contains("HUMAN_DIRECT_ANSWER"));
    Ok(())
}

#[tokio::test]
async fn human_reply_keeps_deferred_question_when_launch_fails_and_resolves_on_success()
-> TestResult {
    let h = setup().await?;
    h.manager
        .set_extra_mcp_provider(Arc::new(|_, _, _| Vec::new()))
        .await;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "提问保留子").await?;
    let mut rx = h.manager.subscribe();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, Uuid::new_v4(), "[DEFERRED_Q]")
        .await?;
    wait_turn_finished(&mut rx, &child_id, None).await?;
    h.manager
        .escalate_owned_child_request(&parent_id, &child_id, "q-def")
        .await?;

    // 回合启动失败：提问必须保留，且不广播 `QuestionResolved`。
    h.fail_send.store(true, Ordering::SeqCst);
    assert!(
        h.manager
            .send_message(&child_id, "[LAUNCH_ERR]", Vec::new(), false)
            .await
            .is_err()
    );
    let detail = h.manager.get_session_detail(&child_id, None, None).await?;
    assert!(detail.pending_questions.iter().any(|q| q.id == "q-def"));
    assert!(
        !detail
            .events
            .iter()
            .any(|env| matches!(env.event, Event::QuestionResolved { .. }))
    );

    // 启动成功后才移除提问并广播已解决。
    h.fail_send.store(false, Ordering::SeqCst);
    h.manager
        .send_message(&child_id, "人工直接回复", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(&e.event, Event::QuestionResolved { question_id, .. } if question_id == "q-def")
    })
    .await?;
    wait_turn_finished(&mut rx, &child_id, None).await?;
    assert!(
        h.manager
            .get_session_detail(&child_id, None, None)
            .await?
            .pending_questions
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn collab_continue_only_checks_configured_authorization_without_probing_models() -> TestResult
{
    let h = setup().await?;
    h.manager
        .set_extra_mcp_provider(Arc::new(|_, _, _| Vec::new()))
        .await;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "静态授权子").await?;
    let mut rx = h.manager.subscribe();
    let turn_id = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &child_id, turn_id, "hello")
        .await?;
    wait_turn_finished(&mut rx, &child_id, Some(&turn_id.to_string())).await?;

    // 授权清单仅含厂商当前并未列出的模型：静态判断仍视为“已配置授权”，续跑不做 CLI 探测。
    let ghost = BTreeMap::from([(ProviderKind::Mock, vec!["ghost-model".to_owned()])]);
    h.manager.set_delegated_models(ghost).await;
    assert!(h.manager.has_configured_delegated_models().await?);
    // 厂商可用但未列出该模型：交集为空，且不属于“探测失败”。
    let (probed, probe_failed) = h.manager.delegated_models_with_probe_state().await?;
    assert!(probed.is_empty() && !probe_failed);
    let consumed = h
        .manager
        .try_collab_continue_batch(&parent_id, |items| {
            let ids: Vec<String> = items.iter().map(|i| i.turn.turn_id.clone()).collect();
            (format!("wake:{}", ids.join(",")), ids)
        })
        .await?;
    assert_eq!(consumed.len(), 1);
    wait_turn_finished(&mut rx, &parent_id, None).await?;
    Ok(())
}
