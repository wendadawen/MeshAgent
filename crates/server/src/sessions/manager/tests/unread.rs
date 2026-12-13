//! 未读状态（含出错会话红点与点击已读消除）与发消息合批落盘单测。

use super::extra::mock_params;
use super::*;
use crate::sessions::CreateChildParams;
use crate::sessions::live::LiveSession;
use crate::storage::Store;
use mesh_protocol::Session;
use uuid::Uuid;

#[tokio::test]
async fn errored_top_level_session_marks_unread_and_clears_on_read_while_interrupted_and_child_stay_read()
-> Result<(), String> {
    let h = harness().await?;
    let mut rx = h.manager.subscribe();
    let parent = h
        .manager
        .create_session(mock_params(None, Some("出错未读测试".into()), None))
        .await
        .map_err(|e| e.to_string())?;

    // 1. 顶层会话回合出错（非打断、未归档）必须标为未读且状态为 Error。
    h.manager
        .send_message(&parent.id, "[FAIL] 触发出错", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok: false,
                interrupted: false,
                ..
            }
        )
    })
    .await?;
    let errored = h
        .manager
        .get_session(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(errored.status, SessionStatus::Error);
    assert!(errored.unread, "顶层出错会话必须置 unread = true");

    // 点开会话调用 mark_session_read 后消除未读红点并广播 SessionUpdated。
    let read = h
        .manager
        .mark_session_read(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!read.unread);
    wait_event(
        &mut rx,
        |e| matches!(e, Event::SessionUpdated { session } if session.id == parent.id && !session.unread),
    )
    .await?;

    // 2. 手动打断不置未读。
    h.manager
        .send_message(&parent.id, "block", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    h.manager
        .interrupt_session(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    let interrupted = h
        .manager
        .get_session(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(interrupted.status, SessionStatus::Idle);
    assert!(!interrupted.unread, "被打断会话不得置未读");

    // 3. 附着子会话出错不置未读（维持协作不变量）。
    let child = h
        .manager
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            title: "出错子会话".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            permission: PermissionMode::Auto,
            cwd: None,
        })
        .await
        .map_err(|e| e.to_string())?;
    h.manager
        .send_message(&child.id, "[FAIL] 子会话出错", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(
            e,
            Event::TurnFinished {
                ok: false,
                interrupted: false,
                ..
            }
        )
    })
    .await?;
    let child_after = h
        .manager
        .get_session(&child.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(child_after.status, SessionStatus::Error);
    assert!(!child_after.unread, "附着子会话出错不得置未读");

    // 4. 已归档顶层会话即使 finish_turn_state(false, false) 也不置未读。
    let archived = Session {
        archived: true,
        status: SessionStatus::Running,
        ..errored
    };
    let live = LiveSession::new(archived, None);
    {
        let mut st = live.inner.lock().await;
        st.turn_id = Some("t-arch".into());
        let finished = st
            .finish_turn_state(false, false)
            .ok_or("finish_turn_state 返回 None")?;
        assert!(!finished.session.unread);
    }

    h.manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.data_dir).await;
    Ok(())
}

#[tokio::test]
async fn send_message_atomically_clears_paused_flag_and_preserves_event_order() -> Result<(), String>
{
    let h = harness().await?;
    let mut rx = h.manager.subscribe();
    let session = h
        .manager
        .create_session(mock_params(None, Some("合批落盘测试".into()), None))
        .await
        .map_err(|e| e.to_string())?;
    h.store
        .set_auto_continue_paused(&session.id, true)
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        h.store
            .is_auto_continue_paused(&session.id)
            .await
            .map_err(|e| e.to_string())?
    );

    h.manager
        .send_message(&session.id, "合批消息", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    assert!(
        !h.store
            .is_auto_continue_paused(&session.id)
            .await
            .map_err(|e| e.to_string())?
    );
    let events = h
        .store
        .list_session_events_before(&session.id, None, 20)
        .await
        .map_err(|e| e.to_string())?;
    let pos_updated = events
        .iter()
        .position(|e| matches!(&e.event, Event::SessionUpdated { session: s } if s.status == SessionStatus::Running))
        .ok_or("缺少 Running SessionUpdated")?;
    let pos_user = events
        .iter()
        .position(|e| matches!(&e.event, Event::UserMessage { text, .. } if text == "合批消息"))
        .ok_or("缺少 UserMessage")?;
    let pos_started = events
        .iter()
        .position(|e| matches!(&e.event, Event::TurnStarted { .. }))
        .ok_or("缺少 TurnStarted")?;
    assert!(pos_updated < pos_user && pos_user < pos_started);

    h.manager.shutdown_all().await;
    let _ = tokio::fs::remove_dir_all(&h.data_dir).await;
    Ok(())
}
