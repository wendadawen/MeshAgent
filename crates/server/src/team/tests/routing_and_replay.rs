//! 协作路由与重放回归测试：审批直达人工、普通提问路由父会话、重复/迟到结束与滞后恢复。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, CollabTurnStatus, DecisionActor, Event, PermissionMode, TurnKind,
};
use serde_json::json;
use tokio::sync::Notify;
use uuid::Uuid;

use super::question_lifecycle::scripted_mock_driver;
use super::{
    TeamHarness, err, make_harness, make_manual_coordinator, wait_event, wait_question_request,
    wait_session_ev, wait_turn_done, wait_turn_ok,
};
use crate::sessions::test_support::{TestHub, TestResult};
use crate::team::events::on_turn_finished;

#[tokio::test]
async fn tool_approval_goes_directly_to_human_while_question_routes_to_parent() -> Result<(), String>
{
    let h = make_harness(Duration::from_millis(250)).await?;
    h.grant_mock_fast().await?;
    let mut rx = h.manager.subscribe();

    // 1. Ask 模式父会话：子会话工具审批直达人工，父会话无权 allow/deny。
    let ask_parent = h.create_parent("Ask父会话", PermissionMode::Ask).await?;
    let (ap_child, ap_turn) = h
        .spawn_mock_child(&ask_parent.id, "审批子", "[need_approval] deploy")
        .await?;
    let ap_ev = wait_session_ev(&mut rx, &ap_child, |ev| {
        matches!(ev, Event::ApprovalRequested { .. })
    })
    .await?;
    let Event::ApprovalRequested { request: ap_req } = ap_ev.event else {
        return Err("预期 ApprovalRequested".into());
    };
    for forbidden in ["allow", "deny"] {
        assert!(
            h.coord
                .call_tool(
                    &ask_parent.id,
                    "mesh_team_decide_request",
                    &json!({
                        "child_id": ap_child,
                        "request_id": ap_req.id,
                        "action": forbidden
                    }),
                )
                .await
                .is_err(),
            "父会话绝不允许通过 {forbidden} 代批工具权限"
        );
    }
    h.manager
        .respond_approval(&ap_child, &ap_req.id, ApprovalDecision::Allow, None)
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &ap_child, |ev| {
        matches!(ev, Event::ApprovalResolved { .. })
    })
    .await?;
    wait_turn_ok(&mut rx, &ap_child, &ap_turn).await?;

    // 2. Ask 模式父会话可以回答子会话普通提问。
    let (q_ask_child, q_ask_turn) = h
        .spawn_mock_child(&ask_parent.id, "Ask提问子", "[ask_question]")
        .await?;
    let q_ask_id = wait_question_request(&mut rx, &q_ask_child, Some(true))
        .await?
        .id;
    assert!(
        h.coord
            .call_tool(
                &ask_parent.id,
                "mesh_team_decide_request",
                &json!({
                    "child_id":q_ask_child,"request_id":q_ask_id,"action":"answer",
                    "answer":[{"item_id":"q-0","option_ids":["无效"],"text":""}]
                })
            )
            .await
            .is_err()
    );
    h.coord
        .call_tool(
            &ask_parent.id,
            "mesh_team_decide_request",
            &json!({
                "child_id": q_ask_child,
                "request_id": q_ask_id,
                "action": "answer",
                "answer": [{"item_id":"q-0","option_ids":["a"],"text":""}]
            }),
        )
        .await?;
    wait_session_ev(&mut rx, &q_ask_child, |ev| {
        matches!(
            ev,
            Event::QuestionResolved {
                resolved_by: DecisionActor::ParentSession,answer,
                ..
            } if answer=="方案A"
        )
    })
    .await?;
    wait_turn_ok(&mut rx, &q_ask_child, &q_ask_turn).await?;

    // 3. Auto 模式父会话：子会话普通提问同样路由父会话，支持主动 escalate 与超时自动上报。
    let auto_parent = h.create_parent("Auto父会话", PermissionMode::Auto).await?;
    let (esc_child, esc_turn) = h
        .spawn_mock_child(&auto_parent.id, "主动升级子", "[ask_question]")
        .await?;
    let esc_q_id = wait_question_request(&mut rx, &esc_child, Some(true))
        .await?
        .id;
    h.coord
        .call_tool(
            &auto_parent.id,
            "mesh_team_decide_request",
            &json!({
                "child_id": esc_child,
                "request_id": esc_q_id,
                "action": "escalate"
            }),
        )
        .await?;
    wait_session_ev(
        &mut rx,
        &esc_child,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &esc_q_id),
    )
    .await?;
    // 升级后父会话无权再回答，仅人可回答。
    assert!(
        h.coord
            .call_tool(
                &auto_parent.id,
                "mesh_team_decide_request",
                &json!({
                    "child_id": esc_child,
                    "request_id": esc_q_id,
                    "action": "answer",
                    "answer": "抢答失败"
                }),
            )
            .await
            .is_err()
    );
    h.manager
        .respond_question(&esc_child, &esc_q_id, "人工拍板")
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &esc_child, |ev| {
        matches!(
            ev,
            Event::QuestionResolved {
                resolved_by: DecisionActor::Human,
                ..
            }
        )
    })
    .await?;
    wait_turn_ok(&mut rx, &esc_child, &esc_turn).await?;

    // 4. 传错 action 不得杀死超时自动上报定时器；超时后上报给人，父会话无权再回答。
    let (to_child, to_turn) = h
        .spawn_mock_child(&auto_parent.id, "超时升级子", "[ask_question]")
        .await?;
    let to_q_id = wait_question_request(&mut rx, &to_child, Some(true))
        .await?
        .id;
    assert!(
        h.coord
            .call_tool(
                &auto_parent.id,
                "mesh_team_decide_request",
                &json!({
                    "child_id": to_child,
                    "request_id": to_q_id,
                    "action": "bad_action"
                }),
            )
            .await
            .is_err()
    );
    wait_session_ev(
        &mut rx,
        &to_child,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &to_q_id),
    )
    .await?;
    assert!(
        h.coord
            .call_tool(
                &auto_parent.id,
                "mesh_team_decide_request",
                &json!({
                    "child_id": to_child,
                    "request_id": to_q_id,
                    "action": "answer",
                    "answer": "超时后不能抢答"
                }),
            )
            .await
            .is_err()
    );
    h.manager
        .respond_question(&to_child, &to_q_id, "超时人工回答")
        .await
        .map_err(err)?;
    wait_turn_ok(&mut rx, &to_child, &to_turn).await?;
    Ok(())
}

#[tokio::test]
async fn detached_and_foreign_children_reject_mcp_stop_answer_and_escalate() -> Result<(), String> {
    let h = make_harness(Duration::from_secs(5)).await?;
    h.grant_mock_fast().await?;
    let mut rx = h.manager.subscribe();
    let parent_a = h.create_parent("父A", PermissionMode::Auto).await?;
    let parent_b = h.create_parent("父B", PermissionMode::Auto).await?;

    // 1. 跨父隔离：父 B 不能停止、代答或上报父 A 的子会话，也不能误删父 A 的待提问记录。
    let (child_a, turn_a) = h
        .spawn_mock_child(&parent_a.id, "A子", "[ask_question]")
        .await?;
    let q_a_id = wait_question_request(&mut rx, &child_a, Some(true))
        .await?
        .id;
    assert!(
        h.coord
            .call_tool(
                &parent_b.id,
                "mesh_team_stop_child",
                &json!({ "child_id": child_a }),
            )
            .await
            .is_err()
    );
    assert!(
        h.coord
            .call_tool(
                &parent_b.id,
                "mesh_team_decide_request",
                &json!({
                    "child_id": child_a,
                    "request_id": q_a_id,
                    "action": "answer",
                    "answer": "跨父抢答"
                }),
            )
            .await
            .is_err()
    );
    assert!(
        h.coord
            .call_tool(
                &parent_b.id,
                "mesh_team_decide_request",
                &json!({
                    "child_id": child_a,
                    "request_id": q_a_id,
                    "action": "escalate"
                }),
            )
            .await
            .is_err()
    );
    // 父 A 自己的代答仍正常生效。
    h.coord
        .call_tool(
            &parent_a.id,
            "mesh_team_decide_request",
            &json!({
                "child_id": child_a,
                "request_id": q_a_id,
                "action": "answer",
                "answer": "父A正常代答"
            }),
        )
        .await?;
    wait_turn_ok(&mut rx, &child_a, &turn_a).await?;
    Ok(())
}

async fn make_manual_harness() -> TestResult<(TeamHarness, Arc<Notify>)> {
    let release = Arc::new(Notify::new());
    let hub = TestHub::with_drivers(
        "team-replay",
        vec![scripted_mock_driver(Arc::clone(&release))],
    )
    .await?;
    let coord = make_manual_coordinator(&hub, Duration::from_secs(30)).await?;
    Ok((TeamHarness { hub, coord }, release))
}

#[tokio::test]
async fn duplicate_and_late_completions_only_publish_and_wake_once() -> TestResult {
    // 这里不启动自动消费，手动将同一完成回调交给协作，能明确等待所有重放都处理完毕。
    let (h, release) = make_manual_harness().await?;
    let parent = h.create_parent("主会话", PermissionMode::Auto).await?.id;
    let mut rx = h.manager.subscribe();
    let (child, first) = h
        .spawn_mock_child(&parent, "协作", "[double_finish]")
        .await?;
    wait_session_ev(&mut rx, &child, |e| {
        matches!(e, Event::ContextUpdated { used: 123, .. })
    })
    .await?;
    let child_events = h
        .store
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

    let complete = async |tid: &str| on_turn_finished(&h.coord, &child, tid, true).await;
    tokio::join!(complete(&first), complete(&first));
    wait_turn_done(&mut rx, &parent, false).await?;
    complete(&first).await;

    // 父会话忙时，第二轮已完成但未消费，第三轮在运行中被归档。
    let (queued, _) = h
        .manager
        .send_message(&parent, "[ask_question]", vec![], false)
        .await?;
    assert!(!queued);
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    let second = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent, &child, second, "第二轮")
        .await?;
    wait_session_ev(&mut rx, &child, |e| {
        matches!(e, Event::TurnFinished { turn_id, ok: true, .. } if *turn_id == second.to_string())
    })
    .await?;
    complete(&second.to_string()).await;
    assert_eq!(
        h.manager
            .list_collab_turns(&parent, Some(&child), true)
            .await?
            .len(),
        1
    );
    let third = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent, &child, third, "[late_finish_after_stop]")
        .await?;
    wait_session_ev(
        &mut rx,
        &child,
        |e| matches!(e, Event::TextDelta { text } if text.contains("before-archive-body")),
    )
    .await?;
    assert!(h.manager.archive_session(&parent, true).await?.archived);
    release.notify_one();
    for archived in [true, false] {
        if !archived {
            assert!(!h.manager.archive_session(&parent, false).await?.archived);
        }
        for id in [&first, &second.to_string(), &third.to_string()] {
            complete(id).await;
        }
        assert!(
            h.manager
                .list_collab_turns(&parent, Some(&child), true)
                .await?
                .is_empty()
        );
    }

    let fourth = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent, &child, fourth, "恢复后的新轮次")
        .await?;
    wait_session_ev(&mut rx, &child, |e| {
        matches!(e, Event::TurnFinished { turn_id, ok: true, .. } if *turn_id == fourth.to_string())
    })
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
    wait_turn_done(&mut rx, &parent, false).await?;
    let mut wakes = Vec::new();
    let mut users = Vec::new();
    for event in h
        .store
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
    let turns = h
        .manager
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
    let child_events = h
        .store
        .list_session_events_range(&child, None, None, 200)
        .await?;
    assert!(!child_events.iter().any(|e| {
        matches!(&e.event, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &third.to_string() || turn_id == "turn")
    }));
    h.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn recover_after_lag_revokes_archived_parent_tokens_and_coalesces_concurrent_calls()
-> TestResult {
    use crate::team::events::recover_after_lag;

    let (h, _release) = make_manual_harness().await?;
    let active_parent = h.create_parent("活跃父", PermissionMode::Auto).await?;
    let archived_parent = h.create_parent("归档父", PermissionMode::Auto).await?;

    // 仅为两父会话签发磁盘令牌文件（不启动事件循环，模拟滞后期间漏收归档事件）。
    let active_mcps = h.coord.mcp_for_session(&active_parent);
    let archived_mcps = h.coord.mcp_for_session(&archived_parent);
    let token_path = |mcps: &[mesh_protocol::ExternalMcpServer]| -> Option<PathBuf> {
        mcps.first().and_then(|s| {
            s.args
                .windows(2)
                .find(|w| w[0] == "--token-file")
                .map(|w| PathBuf::from(&w[1]))
        })
    };
    let active_file = token_path(&active_mcps).ok_or("活跃父未签发令牌文件")?;
    let archived_file = token_path(&archived_mcps).ok_or("归档父未签发令牌文件")?;
    assert!(active_file.is_file() && archived_file.is_file());

    // 归档其中一个父会话（无事件循环消费 SessionUpdated，模拟事件滞后丢失）。
    assert!(
        h.manager
            .archive_session(&archived_parent.id, true)
            .await?
            .archived
    );
    assert!(archived_file.is_file(), "滞后前残留令牌文件仍在磁盘");

    // 并发触发多次 recover_after_lag：单飞合并执行，且差集吊销已归档父会话令牌、保留活跃父令牌。
    tokio::join!(
        recover_after_lag(&h.coord, 0),
        recover_after_lag(&h.coord, 0),
        recover_after_lag(&h.coord, 0)
    );
    assert!(
        !archived_file.exists(),
        "滞后恢复应删除已归档父会话的磁盘令牌"
    );
    assert!(active_file.is_file(), "活跃父会话令牌必须保留");
    assert_eq!(h.coord.issued_token_parents(), vec![active_parent.id]);

    h.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn spawn_dispatch_failure_archives_child_and_broadcasts_archived_event() -> TestResult {
    let (h, _release) = make_manual_harness().await?;
    let parent = h.create_parent("父会话", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();
    // 置位停机屏障令首轮 dispatch_collab_turn 失败，触发 tools.rs 的 archive_owned_child 回收。
    h.manager.shutdown_all().await;
    let res = h
        .coord
        .call_tool(
            &parent.id,
            "mesh_team_spawn_child",
            &serde_json::json!({
                "provider": "mock",
                "model": "mock-fast",
                "task": "必然派发失败",
            }),
        )
        .await;
    assert!(res.is_err());

    // 上层/订阅方应收到该孤儿子会话 archived=true 的 SessionUpdated 广播。
    let env = wait_event(&mut rx, |env| {
        matches!(
            &env.event,
            Event::SessionUpdated { session }
                if session.parent_id.as_deref() == Some(parent.id.as_str()) && session.archived
        )
    })
    .await?;
    let Event::SessionUpdated { session } = env.event else {
        return Err("预期 SessionUpdated".into());
    };
    assert!(h.manager.get_session(&session.id).await?.archived);
    Ok(())
}
