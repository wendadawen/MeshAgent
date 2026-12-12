//! 验证 `dispatch_child_turn` 精确轮次预留：用户轮先到不消耗预留、新建子会话被占用时不误归档或中断。

use std::time::Duration;

use mesh_protocol::{Event, PermissionMode, ProviderKind, SessionStatus};
use uuid::Uuid;

use super::turn_origin::{
    count_parent_system_turns, create_parent, spawn_child, wait_parent_system_turn, wait_session_ev,
};
use super::{make_harness, wait_ev};
use crate::sessions::CreateChildParams;
use crate::team::events::check_silent_children;
use crate::team::scheduler::{InitialDispatch, dispatch_initial_child_turn, requeue_busy_followup};
use crate::team::state::RunningChild;

#[tokio::test]
async fn user_turn_arriving_during_reservation_does_not_consume_parent_turn_id()
-> Result<(), String> {
    let (_, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &repo_dir,
        "预留竞态回归",
        1,
        PermissionMode::Auto,
        1,
    )
    .await?;

    let child_id = spawn_child(&coord, &parent.id, "预留子", "init").await?;
    wait_parent_system_turn(&mut rx, &parent.id).await?;

    // 模拟父派发刚在 running_children 预留唯一 turn_id，尚未抢到子会话锁前，用户轮次先到达。
    let reserved_tid = Uuid::new_v4();
    let reserved_tid_str = reserved_tid.to_string();
    coord.state.lock().await.running_children.insert(
        child_id.clone(),
        RunningChild::new(parent.id.clone(), "worker".into(), reserved_tid_str.clone()),
    );

    // 1. 用户普通直聊先到并完工：不得绑定、不得消耗该预留，也不得唤醒父会话。
    sessions
        .send_message(&child_id, "user-arrived-first", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 2. 用户慢轮次先到并被打断：看门狗不得误触发，打断后仍保留父预留且不唤醒父会话。
    sessions
        .send_message(&child_id, "[slow] user-arrived-second", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TextDelta { .. })
    })
    .await?;
    check_silent_children(&coord).await;
    sessions
        .interrupt_session(&child_id)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;

    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "barrier-before").await?,
        1,
        "预留期间到达的不匹配用户轮次不得唤醒父会话"
    );
    {
        let state = coord.state.lock().await;
        let entry = state
            .running_children
            .get(&child_id)
            .ok_or("不匹配的用户轮次错误消耗了父预留")?;
        assert_eq!(entry.turn_id, reserved_tid_str);
        assert!(!entry.started, "不匹配的用户轮次不得把父预留标记为已启动");
    }

    // 3. 随后父会话使用预留的精确 turn_id 发起派工：本轮完工才消费预留并唤醒父会话一次。
    sessions
        .dispatch_child_turn(&parent.id, &child_id, reserved_tid, "parent-reserved")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                turn_id,
                ok: true,
                ..
            } if turn_id == &reserved_tid_str
        )
    })
    .await?;
    wait_parent_system_turn(&mut rx, &parent.id).await?;
    assert!(
        !coord
            .state
            .lock()
            .await
            .running_children
            .contains_key(&child_id),
        "精确匹配的父轮次完工后应释放预留"
    );
    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "barrier-after").await?,
        2,
        "仅首轮与精确预留父轮各唤醒父会话一次"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn newly_created_child_occupied_by_user_is_not_archived_and_queues_initial_task()
-> Result<(), String> {
    let (_, sessions, coord, git, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &repo_dir,
        "新建子会话被占用",
        1,
        PermissionMode::Auto,
        5,
    )
    .await?;

    // 模拟新建子会话刚落盘（含隔离分支），尚未发起父首轮即被用户直聊占用。
    let child_id = Uuid::new_v4().to_string();
    let child = sessions
        .create_child_session(CreateChildParams {
            id: child_id.clone(),
            parent_id: parent.id.clone(),
            roster_row_id: "worker".into(),
            title: "新子".into(),
            provider: ProviderKind::Mock,
            model: "mock-fast".into(),
            effort: Some("medium".into()),
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            worktree_branch: Some("mesh/new-child".into()),
            worktree_base_branch: Some("main".into()),
            permission: PermissionMode::Auto,
        })
        .await
        .map_err(|e| e.to_string())?;

    sessions
        .send_message(&child.id, "[slow] user-occupied-new", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child.id.as_str())
            && matches!(e.event, Event::TurnStarted { .. })
    })
    .await?;

    let turn_id = Uuid::new_v4();
    let turn_id_str = turn_id.to_string();
    coord.state.lock().await.running_children.insert(
        child.id.clone(),
        RunningChild::new(parent.id.clone(), "worker".into(), turn_id_str.clone()),
    );

    let outcome = dispatch_initial_child_turn(
        &coord,
        &parent.id,
        child.clone(),
        turn_id,
        "parent-initial-task".into(),
    )
    .await?;
    let InitialDispatch::Busy { session, task } = outcome else {
        return Err("子会话已被用户占用时，首轮派发应返回 Busy 而非立即启动".into());
    };
    let (_, _, child_now_idle) = requeue_busy_followup(
        &coord,
        &parent.id,
        "worker",
        &session.id,
        &turn_id_str,
        task,
        false,
    )
    .await;
    assert!(!child_now_idle);

    // 核验：不得误归档、不得清理 worktree、不得中断用户轮、不得落入用户队列。
    let stored = sessions
        .get_session(&child.id)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!stored.archived, "新建子会话被用户占用时不得误归档");
    assert_eq!(
        stored.status,
        SessionStatus::Running,
        "新建子会话被用户占用时不得中断用户轮次"
    );
    assert!(git.removed.lock().await.is_empty(), "不得误删隔离 worktree");
    let detail = sessions
        .get_session_detail(&child.id, None, Some(20))
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        detail.queue.is_empty(),
        "父首轮遇 Busy 只能走协作队列，绝不能写入用户队列"
    );
    assert_eq!(coord.state.lock().await.queued_tasks.len(), 1);

    // 用户结束直聊后：直聊不唤醒父，协作队列中的首轮任务自动出队执行并唤醒父一次。
    sessions
        .interrupt_session(&child.id)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(
        &mut rx,
        &child.id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains("parent-initial-task")),
    )
    .await?;
    wait_parent_system_turn(&mut rx, &parent.id).await?;
    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "barrier-new-child").await?,
        1,
        "被占用的用户轮不得唤醒父会话，仅接续执行的首轮父任务唤醒一次"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}
