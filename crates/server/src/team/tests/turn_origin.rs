//! 验证父会话派发轮次与用户直聊子会话轮次的边界隔离、接续、审批升级与普通停止。

use std::path::Path;
use std::time::{Duration, Instant};

use mesh_protocol::{
    ApprovalDecision, Event, EventEnvelope, PermissionMode, ProviderKind, Session, SessionStatus,
    TurnKind,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::{make_harness, mock_roster, wait_ev};
use crate::sessions::{CreateSessionParams, SessionManager};
use crate::team::TeamCoordinator;
use crate::team::events::check_silent_children;

pub(super) async fn create_parent(
    sessions: &SessionManager,
    repo_dir: &Path,
    title: &str,
    count: u8,
    child_perm: PermissionMode,
    wake_mins: u32,
) -> Result<Session, String> {
    sessions
        .create_session(CreateSessionParams {
            provider: ProviderKind::Mock,
            model: Some("mock-fast".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(repo_dir.to_string_lossy().into_owned()),
            title: Some(title.into()),
            permission: Some(PermissionMode::Auto),
            roster: Some(mock_roster(count, Some(child_perm), wake_mins)),
        })
        .await
        .map_err(|e| e.to_string())
}

pub(super) async fn spawn_child(
    coord: &std::sync::Arc<TeamCoordinator>,
    parent_id: &str,
    title: &str,
    task: &str,
) -> Result<String, String> {
    let spawned: Value = serde_json::from_str(
        &coord
            .call_tool(
                parent_id,
                "mesh_team_spawn_child",
                &json!({ "row_id": "worker", "title": title, "task": task }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())?;
    spawned["child_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "缺少 child_id".into())
}

pub(super) async fn wait_session_ev<F>(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    mut pred: F,
) -> Result<EventEnvelope, String>
where
    F: FnMut(&Event) -> bool,
{
    wait_ev(rx, |e| {
        e.session_id.as_deref() == Some(sid) && pred(&e.event)
    })
    .await
}

async fn send_followup(
    coord: &std::sync::Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
    message: &str,
) -> Result<Value, String> {
    serde_json::from_str(
        &coord
            .call_tool(
                parent_id,
                "mesh_team_send_to_child",
                &json!({ "child_id": child_id, "message": message }),
            )
            .await?,
    )
    .map_err(|e| e.to_string())
}

pub(super) async fn wait_parent_system_turn(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    parent_id: &str,
) -> Result<(), String> {
    wait_session_ev(rx, parent_id, |ev| {
        matches!(
            ev,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(rx, parent_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    Ok(())
}

/// 在父会话跑一轮带唯一标记的同步消息并等待回显完工，零 `sleep` 核验系统唤醒总次数。
pub(super) async fn count_parent_system_turns(
    sessions: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    parent_id: &str,
    barrier: &str,
) -> Result<usize, String> {
    sessions
        .send_message(parent_id, barrier, Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(
        rx,
        parent_id,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains(barrier)),
    )
    .await?;
    wait_session_ev(rx, parent_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let detail = sessions
        .get_session_detail(parent_id, None, Some(300))
        .await
        .map_err(|e| e.to_string())?;
    Ok(detail
        .events
        .iter()
        .filter(|env| {
            matches!(
                env.event,
                Event::TurnStarted {
                    kind: TurnKind::System,
                    ..
                }
            )
        })
        .count())
}

#[tokio::test]
async fn direct_user_turn_on_idle_child_never_wakes_parent_or_watchdog() -> Result<(), String> {
    let (_, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &repo_dir,
        "轮次归属隔离",
        1,
        PermissionMode::Auto,
        1,
    )
    .await?;

    // 1. 父会话派发子会话：首轮完工应唤醒父会话恰好一次。
    let child_id = spawn_child(&coord, &parent.id, "子1", "parent-init").await?;
    wait_parent_system_turn(&mut rx, &parent.id).await?;

    // 2. 用户直接向空闲子会话发普通消息：完成后不得唤醒父会话。
    let (queued, _) = sessions
        .send_message(&child_id, "user-direct-once", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!queued);
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 3. 用户直接向子会话发长轮次：不占父运行表、不触发父看门狗，打断后也不唤醒父会话。
    sessions
        .send_message(&child_id, "[slow] user-direct-slow", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TextDelta { .. })
    })
    .await?;
    assert!(
        !coord
            .state
            .lock()
            .await
            .running_children
            .contains_key(&child_id),
        "用户直聊轮次不得登记到父派发运行表"
    );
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
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "barrier-1").await?,
        1,
        "两轮用户直聊子会话后，父会话只能收到最初派发的那一次系统唤醒"
    );

    // 4. 随后由父会话再次通过 send_to_child 续聊：本次完工必须正常唤醒父会话且只回一次。
    let follow = send_followup(&coord, &parent.id, &child_id, "parent-second").await?;
    assert_eq!(follow["status"], "sent");
    wait_parent_system_turn(&mut rx, &parent.id).await?;
    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "barrier-2").await?,
        2,
        "父续聊完工后父会话累计系统唤醒次数应恰好为 2"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn user_queued_turn_after_parent_turn_wakes_parent_once_and_drains_followup()
-> Result<(), String> {
    let (_, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &repo_dir,
        "交错队列测试",
        1,
        PermissionMode::Auto,
        5,
    )
    .await?;

    // 父派发首轮停在提问处，确保后续排入用户队列与编组续聊队列时首轮尚未结束。
    let child_id = spawn_child(&coord, &parent.id, "交错子", "[ask_question]").await?;
    let q_ev = wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::QuestionRequested { .. })
    })
    .await?;
    let Event::QuestionRequested { request } = q_ev.event else {
        return Err("预期 QuestionRequested".into());
    };

    // 首轮未结束时：用户直聊排入子会话内部队列，同时父会话发 send_to_child 排入编组队列。
    let (user_queued, _) = sessions
        .send_message(&child_id, "user-queued-turn", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    assert!(user_queued, "运行中向子会话直发消息应进入子会话队列");
    let follow = send_followup(&coord, &parent.id, &child_id, "parent-queued-followup").await?;
    assert_eq!(follow["status"], "queued");

    // 放行首轮：首轮完成后子会话先执行用户排队轮次，再接续执行父排队续聊。
    sessions
        .respond_question(&child_id, &request.id, "放行首轮")
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("user-queued-turn"))
    })
    .await?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("parent-queued-followup"))
    })
    .await?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    let mut final_count = 0;
    for round in 0..4 {
        let marker = format!("barrier-check-{round}");
        final_count = count_parent_system_turns(&sessions, &mut rx, &parent.id, &marker).await?;
        if final_count >= 2 {
            break;
        }
        wait_parent_system_turn(&mut rx, &parent.id).await?;
    }
    assert_eq!(
        final_count, 2,
        "三轮交错（父首轮 + 用户排队轮 + 父续聊轮）只能唤醒父会话两次"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn parent_followup_behind_running_user_turn_drains_after_user_turn_finishes()
-> Result<(), String> {
    let (_, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &repo_dir,
        "直聊后接续测试",
        1,
        PermissionMode::Auto,
        5,
    )
    .await?;

    let child_id = spawn_child(&coord, &parent.id, "接续子", "init-turn").await?;
    wait_parent_system_turn(&mut rx, &parent.id).await?;

    // 用户直接启动运行中轮次；父会话此时 send_to_child 必须排队，等用户轮次结束后自动接续。
    sessions
        .send_message(&child_id, "[slow] user-busy", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(e.event, Event::TurnStarted { .. })
    })
    .await?;
    let follow = send_followup(&coord, &parent.id, &child_id, "after-user-turn").await?;
    assert_eq!(follow["status"], "queued");

    // 打断用户直聊轮次：不得唤醒父会话，且应自动出队启动父续聊并在完工后唤醒父会话一次。
    sessions
        .interrupt_session(&child_id)
        .await
        .map_err(|e| e.to_string())?;
    wait_ev(&mut rx, |e| {
        e.session_id.as_deref() == Some(child_id.as_str())
            && matches!(&e.event, Event::TextDelta { text } if text.contains("after-user-turn"))
    })
    .await?;
    wait_parent_system_turn(&mut rx, &parent.id).await?;
    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "barrier").await?,
        2,
        "被打断的用户直聊不得唤醒父会话，仅首轮与父续聊各唤醒一次"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn ask_child_direct_turn_escalates_requests_without_waking_parent() -> Result<(), String> {
    // 故意拉长超时（60s），验证用户直聊触发的审批/提问是立即上报而非等超时。
    let (_, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_secs(60)).await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &repo_dir,
        "直聊审批边界",
        1,
        PermissionMode::Ask,
        5,
    )
    .await?;

    let child_id = spawn_child(&coord, &parent.id, "Ask直聊子", "warmup").await?;
    wait_parent_system_turn(&mut rx, &parent.id).await?;

    // 用户直聊触发工具审批：必须立即升级给人，父会话无权裁决且不被唤醒。
    sessions
        .send_message(&child_id, "[need_approval] direct-op", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let ap_esc = wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(
            ev,
            Event::RequestEscalated {
                is_question: false,
                ..
            }
        )
    })
    .await?;
    let Event::RequestEscalated {
        request_id: ap_id, ..
    } = ap_esc.event
    else {
        return Err("预期审批立即升级".into());
    };
    assert!(
        coord
            .call_tool(
                &parent.id,
                "mesh_team_decide_request",
                &json!({ "child_id": child_id, "request_id": ap_id, "action": "allow" }),
            )
            .await
            .is_err()
    );
    sessions
        .respond_approval(&child_id, &ap_id, ApprovalDecision::Allow)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    // 用户直聊触发提问：同样立即升级给人且不唤醒父会话。
    sessions
        .send_message(&child_id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    let q_esc = wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(
            ev,
            Event::RequestEscalated {
                is_question: true,
                ..
            }
        )
    })
    .await?;
    let Event::RequestEscalated {
        request_id: q_id, ..
    } = q_esc.event
    else {
        return Err("预期提问立即升级".into());
    };
    sessions
        .respond_question(&child_id, &q_id, "人直接回答")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;

    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "barrier-ask").await?,
        1,
        "Ask 子会话在用户直聊期间的审批、提问与完工均不得唤醒父会话"
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}

#[tokio::test]
async fn normal_stop_only_interrupts_target_session_without_affecting_peers() -> Result<(), String>
{
    let (_, sessions, coord, _, repo_dir, base) = make_harness(Duration::from_secs(5)).await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(
        &sessions,
        &repo_dir,
        "普通停止边界",
        2,
        PermissionMode::Auto,
        5,
    )
    .await?;

    let child1 = spawn_child(&coord, &parent.id, "子1", "[slow] work-1").await?;
    let child2 = spawn_child(&coord, &parent.id, "子2", "[slow] work-2").await?;
    wait_session_ev(&mut rx, &child1, |ev| {
        matches!(ev, Event::TurnStarted { .. })
    })
    .await?;
    wait_session_ev(&mut rx, &child2, |ev| {
        matches!(ev, Event::TurnStarted { .. })
    })
    .await?;

    // 父会话普通停止：只打断父会话当前轮次，不得连带打断运行中的子会话。
    sessions
        .send_message(&parent.id, "[slow] parent-work", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnStarted { .. })
    })
    .await?;
    sessions
        .interrupt_session(&parent.id)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;
    for cid in [&child1, &child2] {
        assert_eq!(
            sessions
                .get_session(cid)
                .await
                .map_err(|e| e.to_string())?
                .status,
            SessionStatus::Running,
            "普通停止父会话不得连带打断子会话 {cid}"
        );
    }

    // 停止单个子会话：只打断 child1，不得影响兄弟子会话 child2，也不得影响运行中的父会话。
    sessions
        .send_message(&parent.id, "[slow] parent-work-2", Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnStarted { .. })
    })
    .await?;
    sessions
        .interrupt_session(&child1)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &child1, |ev| {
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
        sessions
            .get_session(&child2)
            .await
            .map_err(|e| e.to_string())?
            .status,
        SessionStatus::Running,
        "停止 child1 不得连带打断兄弟会话 child2"
    );
    assert_eq!(
        sessions
            .get_session(&parent.id)
            .await
            .map_err(|e| e.to_string())?
            .status,
        SessionStatus::Running,
        "停止 child1 不得连带打断父会话"
    );

    // 验证 child2 仍被父看门狗正常跟踪（未被普通停止误清）。
    if let Some(entry) = coord.state.lock().await.running_children.get_mut(&child2) {
        entry.last_output_at = Instant::now() - Duration::from_secs(600);
    }
    check_silent_children(&coord).await;
    assert!(
        coord
            .state
            .lock()
            .await
            .running_children
            .get(&child2)
            .is_some_and(|e| e.last_wake_at.is_some())
    );

    coord.shutdown();
    let _ = tokio::fs::remove_dir_all(&base).await;
    Ok(())
}
