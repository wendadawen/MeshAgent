//! 驱动重复结束与总控重放是两个不同的入口；分别验证历史与主会话唤醒。

use mesh_protocol::{CollabTurnStatus, Event, PermissionMode, TurnKind};
use uuid::Uuid;

use super::lag_reconcile::make_lag_harness;
use super::{create_parent, spawn_mock_child, wait_session_ev};
use crate::storage::Store;
use crate::team::events::on_turn_finished;

#[tokio::test]
async fn duplicate_and_late_completions_only_publish_and_wake_once()
-> Result<(), Box<dyn std::error::Error>> {
    // 这里不启动自动消费，手动将同一完成回调交给总控，能明确等待所有重放都处理完毕。
    let (store, sessions, coord, release, _, _, _, work, base) = make_lag_harness(32).await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto)
        .await?
        .id;
    let mut rx = sessions.subscribe();
    let (child, first) = spawn_mock_child(&coord, &parent, "协作", "[double_finish]").await?;
    wait_session_ev(&mut rx, &child, |e| {
        matches!(e, Event::ContextUpdated { used: 123, .. })
    })
    .await?;
    let child_events = store
        .list_session_events_range(&child, None, None, 100)
        .await?;
    let finishes: Vec<_> = child_events
        .iter()
        .filter_map(|e| match &e.event {
            Event::TurnFinished { turn_id, .. } => Some(turn_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(finishes, [first.as_str()], "不能编造第二个轮次");

    let complete = async |tid: &str| on_turn_finished(&coord, &child, tid, true).await;
    tokio::join!(complete(&first), complete(&first));
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    complete(&first).await;

    // 父会话忙时，第二轮已完成但未消费，第三轮在运行中被归档。
    let (queued, _) = sessions
        .send_message(&parent, "[ask_question]", vec![], false)
        .await?;
    assert!(!queued);
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    let second = Uuid::new_v4();
    sessions
        .dispatch_collab_turn(&parent, &child, second, "第二轮")
        .await?;
    wait_session_ev(&mut rx,&child,|e| matches!(e, Event::TurnFinished {turn_id, ok:true,..} if *turn_id == second.to_string())).await?;
    complete(&second.to_string()).await;
    assert_eq!(
        sessions
            .list_collab_turns(&parent, Some(&child), true)
            .await?
            .len(),
        1
    );
    let third = Uuid::new_v4();
    sessions
        .dispatch_collab_turn(&parent, &child, third, "[late_finish_after_stop]")
        .await?;
    wait_session_ev(
        &mut rx,
        &child,
        |e| matches!(e, Event::TextDelta {text} if text.contains("before-archive-body")),
    )
    .await?;
    assert!(sessions.archive_session(&parent, true).await?.archived);
    release.notify_one();
    for archived in [true, false] {
        if !archived {
            assert!(!sessions.archive_session(&parent, false).await?.archived);
        }
        for id in [&first, &second.to_string(), &third.to_string()] {
            complete(id).await;
        }
        assert!(
            sessions
                .list_collab_turns(&parent, Some(&child), true)
                .await?
                .is_empty()
        );
    }

    let fourth = Uuid::new_v4();
    sessions
        .dispatch_collab_turn(&parent, &child, fourth, "恢复后的新轮次")
        .await?;
    wait_session_ev(
        &mut rx,
        &child,
        |e| matches!(e, Event::TurnFinished {turn_id,ok:true,..} if *turn_id == fourth.to_string()),
    )
    .await?;
    complete(&fourth.to_string()).await;
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(
            e,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let mut wakes = Vec::new();
    let mut users = Vec::new();
    for event in store
        .list_session_events_range(&parent, None, None, 200)
        .await?
    {
        match event.event {
            Event::UserMessage { text, .. } => users.push(text),
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            } => wakes.push(String::new()),
            Event::TextDelta { text } if let Some(wake) = wakes.last_mut() => wake.push_str(&text),
            _ => {}
        }
    }
    assert_eq!(users, ["[ask_question]"]);
    assert_eq!(wakes.len(), 2);
    assert!(wakes[0].contains(&first) && wakes[1].contains(&fourth.to_string()));
    let turns = sessions
        .list_collab_turns(&parent, Some(&child), false)
        .await?;
    assert_eq!(turns.len(), 4);
    for (index, turn) in turns.iter().enumerate() {
        assert_eq!(turn.round as usize, index + 1);
        assert!(turn.handled_at.is_some());
        assert_eq!(
            turn.status,
            if index == 2 {
                CollabTurnStatus::Interrupted
            } else {
                CollabTurnStatus::Done
            }
        );
        if index < 3 {
            assert!(!wakes[1].contains(&turn.turn_id));
        }
    }
    let child_events = store
        .list_session_events_range(&child, None, None, 200)
        .await?;
    assert!(!child_events.iter().any(|e| matches!(&e.event, Event::TurnFinished {turn_id,ok:true,..} if turn_id == &third.to_string() || turn_id == "turn")));
    coord.shutdown();
    sessions.shutdown_all().await;
    std::fs::remove_dir_all(base)?;
    Ok(())
}
