//! 工具权限直达人工、普通提问父可回答/升级/超时上报（覆盖 Auto 与 Ask 两种父会话权限模式）。

use std::collections::BTreeMap;
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, DecisionActor, Event, PermissionMode, ProviderKind};
use serde_json::json;

use super::{create_parent, make_harness, set_delegated_models, spawn_mock_child, wait_session_ev};
use crate::storage::Store;

#[tokio::test]
async fn tool_approval_goes_directly_to_human_while_question_routes_to_parent() -> Result<(), String>
{
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_millis(250)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();

    // 1. Ask 模式父会话：子会话工具审批直达人工（awaiting_parent == false），父会话无权 allow/deny。
    let ask_parent =
        create_parent(&sessions, &work_dir, "Ask父会话", PermissionMode::Ask, None).await?;
    let (ap_child, ap_turn) =
        spawn_mock_child(&coord, &ask_parent.id, "审批子", "[need_approval] deploy").await?;
    let ap_ev = wait_session_ev(&mut rx, &ap_child, |ev| {
        matches!(ev, Event::ApprovalRequested { .. })
    })
    .await?;
    let ap_req = match ap_ev.event {
        Event::ApprovalRequested { request } => request,
        _ => return Err("预期 ApprovalRequested".into()),
    };
    assert!(
        !ap_req.awaiting_parent,
        "工具权限审批必须直达人工，严禁设置 awaiting_parent"
    );
    for forbidden in ["allow", "deny"] {
        assert!(
            coord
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
    sessions
        .respond_approval(&ap_child, &ap_req.id, ApprovalDecision::Allow)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &ap_child, |ev| {
        matches!(
            ev,
            Event::ApprovalResolved {
                resolved_by: DecisionActor::Human,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(
        &mut rx,
        &ap_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &ap_turn),
    )
    .await?;

    // 2. Ask 模式父会话可以回答子会话普通提问。
    let (q_ask_child, q_ask_turn) =
        spawn_mock_child(&coord, &ask_parent.id, "Ask提问子", "[ask_question]").await?;
    let q_ask_ev = wait_session_ev(
        &mut rx,
        &q_ask_child,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let q_ask_id = match q_ask_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期 QuestionRequested".into()),
    };
    coord
        .call_tool(
            &ask_parent.id,
            "mesh_team_decide_request",
            &json!({
                "child_id": q_ask_child,
                "request_id": q_ask_id,
                "action": "answer",
                "answer": "采用方案A"
            }),
        )
        .await?;
    wait_session_ev(&mut rx, &q_ask_child, |ev| {
        matches!(
            ev,
            Event::QuestionResolved {
                resolved_by: DecisionActor::ParentSession,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(
        &mut rx,
        &q_ask_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &q_ask_turn),
    )
    .await?;

    // 3. Auto 模式父会话：子会话普通提问同样路由父会话，支持主动 escalate 与超时自动上报。
    let auto_parent = create_parent(
        &sessions,
        &work_dir,
        "Auto父会话",
        PermissionMode::Auto,
        None,
    )
    .await?;
    let (esc_child, esc_turn) =
        spawn_mock_child(&coord, &auto_parent.id, "主动升级子", "[ask_question]").await?;
    let esc_q_ev = wait_session_ev(
        &mut rx,
        &esc_child,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let esc_q_id = match esc_q_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期 QuestionRequested".into()),
    };
    coord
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
    wait_session_ev(&mut rx, &esc_child, |ev| {
        matches!(
            ev,
            Event::RequestEscalated { request_id, is_question: true } if request_id == &esc_q_id
        )
    })
    .await?;
    // 升级后父会话无权再回答，仅人可回答。
    assert!(
        coord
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
    sessions
        .respond_question(&esc_child, &esc_q_id, "人工拍板")
        .await
        .map_err(|e| e.to_string())?;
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
    wait_session_ev(
        &mut rx,
        &esc_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &esc_turn),
    )
    .await?;

    // 4. 传错 action 不得杀死超时自动上报定时器；超时后上报给人，父会话无权再回答。
    let (to_child, to_turn) =
        spawn_mock_child(&coord, &auto_parent.id, "超时升级子", "[ask_question]").await?;
    let to_q_ev = wait_session_ev(
        &mut rx,
        &to_child,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let to_q_id = match to_q_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期 QuestionRequested".into()),
    };
    assert!(
        coord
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
    wait_session_ev(&mut rx, &to_child, |ev| {
        matches!(
            ev,
            Event::RequestEscalated { request_id, is_question: true } if request_id == &to_q_id
        )
    })
    .await?;
    assert!(
        coord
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
    sessions
        .respond_question(&to_child, &to_q_id, "超时人工回答")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(
        &mut rx,
        &to_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &to_turn),
    )
    .await?;

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn detached_and_foreign_children_reject_mcp_stop_answer_and_escalate() -> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(5)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent_a = create_parent(&sessions, &work_dir, "父A", PermissionMode::Auto, None).await?;
    let parent_b = create_parent(&sessions, &work_dir, "父B", PermissionMode::Auto, None).await?;

    // 1. 跨父隔离：父 B 不能停止、代答或上报父 A 的子会话，也不能误删父 A 的待提问记录。
    let (child_a, turn_a) = spawn_mock_child(&coord, &parent_a.id, "A子", "[ask_question]").await?;
    let q_a_ev = wait_session_ev(
        &mut rx,
        &child_a,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let q_a_id = match q_a_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期 QuestionRequested".into()),
    };
    assert!(
        coord
            .call_tool(
                &parent_b.id,
                "mesh_team_stop_child",
                &json!({ "child_id": child_a }),
            )
            .await
            .is_err()
    );
    assert!(
        coord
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
        coord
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
    coord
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
    wait_session_ev(
        &mut rx,
        &child_a,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &turn_a),
    )
    .await?;

    // 2. 单独继续后：旧父 A 不能通过 MCP 停止、代答、上报或续派，独立会话保持运行等待人工回答。
    let (detached_child, detached_turn) =
        spawn_mock_child(&coord, &parent_a.id, "独立子", "[ask_question]").await?;
    let q_det_ev = wait_session_ev(
        &mut rx,
        &detached_child,
        |ev| matches!(ev, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let q_det_id = match q_det_ev.event {
        Event::QuestionRequested { request } => request.id,
        _ => return Err("预期 QuestionRequested".into()),
    };
    sessions
        .detach_session(&detached_child)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(&mut rx, &detached_child, |ev| {
        matches!(ev, Event::RequestEscalated { request_id, is_question: true } if request_id == &q_det_id)
    })
    .await?;

    for (tool, args) in [
        (
            "mesh_team_stop_child",
            json!({ "child_id": detached_child }),
        ),
        (
            "mesh_team_decide_request",
            json!({
                "child_id": detached_child,
                "request_id": q_det_id,
                "action": "answer",
                "answer": "旧父越权代答"
            }),
        ),
        (
            "mesh_team_decide_request",
            json!({
                "child_id": detached_child,
                "request_id": q_det_id,
                "action": "escalate"
            }),
        ),
        (
            "mesh_team_send_to_child",
            json!({ "child_id": detached_child, "message": "旧父越权续派" }),
        ),
    ] {
        assert!(
            coord.call_tool(&parent_a.id, tool, &args).await.is_err(),
            "脱离后旧父调用 {tool} 必须被拒"
        );
    }
    let after_attempts = sessions
        .get_session(&detached_child)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(
        after_attempts.status,
        mesh_protocol::SessionStatus::WaitingApproval
    );
    assert!(
        !store
            .is_auto_continue_paused(&detached_child)
            .await
            .map_err(|e| e.to_string())?
    );
    sessions
        .respond_question(&detached_child, &q_det_id, "人工接手回答")
        .await
        .map_err(|e| e.to_string())?;
    wait_session_ev(
        &mut rx,
        &detached_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &detached_turn),
    )
    .await?;

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}
