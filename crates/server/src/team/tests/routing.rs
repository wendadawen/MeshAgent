//! 工具权限直达人工、普通提问父可回答/升级/超时上报（覆盖 Auto 与 Ask 两种父会话权限模式）。

use std::time::Duration;

use mesh_protocol::{ApprovalDecision, DecisionActor, Event, PermissionMode};
use serde_json::json;

use super::{err, make_harness, wait_question_request, wait_session_ev, wait_turn_ok};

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
    h.coord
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
