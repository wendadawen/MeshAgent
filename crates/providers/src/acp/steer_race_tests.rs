//! ACP 原生插话与权限审批/交互提问竞态回归测试：
//! 覆盖挂起审批/提问直接回落排队、自动审批毫秒竞态拒收即时重发、主轮结束后补发与打断清理。

use std::time::Duration;

use mesh_protocol::PermissionMode;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::acp::upgrade_tests::setup_pair;
use crate::test_support::recv_event;
use crate::traits::{DriverEvent, DriverSession, ProviderError, TurnInput};

const INTERACTION_BLOCKED_ERR: &str = "Can't add this prompt to session sid-1: the running prompt is waiting for a permission or question answer; answer it or send session/cancel, then send this prompt again";

fn permission_request_frame(id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": "sid-1",
            "toolCall": { "toolCallId": "tc-1", "title": "run_command", "kind": "execute" },
            "options": [
                { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" }
            ]
        }
    })
}

#[tokio::test]
async fn steer_returns_unsupported_when_approval_or_question_is_pending() {
    let (session, _state, mut rx, mut peer, _rpc) = setup_pair(PermissionMode::Ask, true).await;
    session
        .send_turn(TurnInput::text("main"))
        .await
        .expect("send main");
    let first_req = peer.recv().await;
    assert_eq!(first_req["method"], "session/prompt");

    // 1. 挂起工具审批期间，steer 必须返回 Unsupported（交由会话层回落排队），绝不向 CLI 发送冲突 prompt。
    peer.send(&permission_request_frame("perm-1")).await;
    let approval_id = match recv_event(&mut rx).await {
        DriverEvent::ApprovalRequested { approval_id, .. } => approval_id,
        other => panic!("期望 ApprovalRequested，实际: {other:?}"),
    };
    let err = session
        .steer(&TurnInput::text("审批中插话"))
        .await
        .expect_err("审批挂起时不得发原生插话");
    assert!(matches!(err, ProviderError::Unsupported(_)));

    // 2. 批准后允许正常原生插话；随后再注入同步提问，提问挂起时同样回落 Unsupported。
    session
        .respond_approval(&approval_id, mesh_protocol::ApprovalDecision::Allow)
        .await
        .expect("approve");
    let perm_reply = peer.recv().await;
    assert_eq!(perm_reply["id"], "perm-1");

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": "q-1",
        "method": "elicitation/create",
        "params": {
            "sessionId": "sid-1",
            "message": "请选择方案",
            "requestedSchema": {
                "type": "object",
                "properties": { "choice": { "type": "string", "enum": ["A", "B"] } },
                "required": ["choice"]
            }
        }
    }))
    .await;
    let question_id = match recv_event(&mut rx).await {
        DriverEvent::QuestionRequested { question_id, .. } => question_id,
        other => panic!("期望 QuestionRequested，实际: {other:?}"),
    };
    let err = session
        .steer(&TurnInput::text("提问中插话"))
        .await
        .expect_err("提问挂起时不得发原生插话");
    assert!(matches!(err, ProviderError::Unsupported(_)));

    session
        .respond_question(
            &question_id,
            &[crate::question::answer("choice", &["A"], "")],
        )
        .await
        .expect("answer");
    let q_reply = peer.recv().await;
    assert_eq!(q_reply["id"], "q-1");

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": first_req["id"],
        "result": { "stopReason": "end_turn" }
    }))
    .await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
}

#[tokio::test]
async fn steer_rejected_by_auto_permission_race_retries_midturn_and_succeeds() {
    let (session, _state, mut rx, mut peer, _rpc) = setup_pair(PermissionMode::Auto, true).await;
    session
        .send_turn(TurnInput::text("主消息"))
        .await
        .expect("send main");
    let first_req = peer.recv().await;
    assert_eq!(first_req["method"], "session/prompt");

    // 模拟真实线上毫秒竞态：用户插话先进入 stdin，CLI 恰好处于自动审批等待窗口并立即拒收该插话。
    session
        .steer(&TurnInput::text("正式"))
        .await
        .expect("steer sent");
    let steer_req_1 = peer.recv().await;
    assert_eq!(steer_req_1["method"], "session/prompt");
    assert_eq!(steer_req_1["params"]["prompt"][0]["text"], "正式");

    // CLI 立刻返回拒收错误，同时发出需要自动放行的权限请求。
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": steer_req_1["id"],
        "error": { "code": -32000, "message": INTERACTION_BLOCKED_ERR }
    }))
    .await;
    peer.send(&permission_request_frame("auto-perm-1")).await;

    // 自动审批放行后，turn_runner 必须在主轮仍在运行时即时重发同一句插话「正式」。
    let perm_reply = timeout(Duration::from_secs(2), peer.recv())
        .await
        .expect("等待自动审批回包");
    assert_eq!(perm_reply["id"], "auto-perm-1");

    let steer_req_2 = timeout(Duration::from_secs(2), peer.recv())
        .await
        .expect("审批完成后必须自动重发插话");
    assert_eq!(steer_req_2["method"], "session/prompt");
    assert_eq!(steer_req_2["params"]["prompt"][0]["text"], "正式");

    // 主轮与重发插话均正常 end_turn，整轮成功且用量合并，不得因早先拒收误报失败。
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": first_req["id"],
        "result": {
            "stopReason": "end_turn",
            "usage": { "inputTokens": 100, "outputTokens": 20, "totalTokens": 120 }
        }
    }))
    .await;
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": steer_req_2["id"],
        "result": {
            "stopReason": "end_turn",
            "usage": { "inputTokens": 30, "outputTokens": 10, "totalTokens": 40 }
        }
    }))
    .await;
    match recv_event(&mut rx).await {
        DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: Some(u),
        } => {
            assert_eq!(u.total_tokens, 160);
        }
        other => panic!("期望整轮成功并合并用量，实际: {other:?}"),
    }
}

#[tokio::test]
async fn steer_exceeding_midturn_retries_defers_until_main_end_turn_without_failing_turn() {
    let (session, _state, mut rx, mut peer, _rpc) = setup_pair(PermissionMode::Auto, true).await;
    session
        .send_turn(TurnInput::text("主任务"))
        .await
        .expect("send main");
    let first_req = peer.recv().await;

    session
        .steer(&TurnInput::text("补充要求"))
        .await
        .expect("steer sent");

    // 连续 4 次在主轮运行期因自动审批窗口拒收插话（初发 + 3 次轮内重试），应暂存至主轮完成后补发。
    for round in 0..4 {
        let req = timeout(Duration::from_secs(2), peer.recv())
            .await
            .expect("收到插话请求");
        assert_eq!(req["method"], "session/prompt");
        assert_eq!(req["params"]["prompt"][0]["text"], "补充要求");
        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "error": { "code": -32000, "message": INTERACTION_BLOCKED_ERR }
        }))
        .await;
        if round < 3 {
            let pid = format!("perm-{round}");
            peer.send(&permission_request_frame(&pid)).await;
            let reply = timeout(Duration::from_secs(2), peer.recv())
                .await
                .expect("自动放行回包");
            assert_eq!(reply["id"], pid);
        }
    }

    // 主轮先完成 end_turn，紧接着 turn_runner 在空闲连接上补发「补充要求」。
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": first_req["id"],
        "result": { "stopReason": "end_turn" }
    }))
    .await;
    let deferred_req = timeout(Duration::from_secs(2), peer.recv())
        .await
        .expect("主轮结束后应自动补发暂存插话");
    assert_eq!(deferred_req["method"], "session/prompt");
    assert_eq!(deferred_req["params"]["prompt"][0]["text"], "补充要求");

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": deferred_req["id"],
        "result": { "stopReason": "end_turn" }
    }))
    .await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            ..
        }
    ));
}

#[tokio::test]
async fn cancel_while_rejected_steer_waiting_for_retry_drops_retry_and_exits_interrupted() {
    let (session, _state, mut rx, mut peer, _rpc) = setup_pair(PermissionMode::Ask, true).await;
    session
        .send_turn(TurnInput::text("长任务"))
        .await
        .expect("send main");
    let first_req = peer.recv().await;

    session
        .steer(&TurnInput {
            delivery_id: Some("k".into()),
            ..TurnInput::text("被取消的插话")
        })
        .await
        .expect("steer sent");
    let steer_req = peer.recv().await;

    // 模拟插话被拒收同时进入 Ask 审批挂起（因此不会立刻重试，而是停在 retry_queue）。
    peer.send(&permission_request_frame("ask-perm-1")).await;
    let _ = recv_event(&mut rx).await;
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": steer_req["id"],
        "error": { "code": -32000, "message": INTERACTION_BLOCKED_ERR }
    }))
    .await;

    // 用户触发打断：必须先取消审批并发送 session/cancel，绝不得重发被取消的插话。
    session.interrupt().await.expect("interrupt");
    let mut saw_cancel = false;
    for _ in 0..2 {
        let frame = timeout(Duration::from_secs(2), peer.recv())
            .await
            .expect("期望审批取消回包与 session/cancel");
        assert_ne!(
            frame.get("method").and_then(Value::as_str),
            Some("session/prompt"),
            "打断后严禁补发待重试插话"
        );
        if frame.get("method").and_then(Value::as_str) == Some("session/cancel") {
            saw_cancel = true;
        }
    }
    assert!(saw_cancel);

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": first_req["id"],
        "result": { "stopReason": "cancelled" }
    }))
    .await;
    let mut waiting = None;
    let done = loop {
        match recv_event(&mut rx).await {
            DriverEvent::SteerWaiting { id, waiting: w } => waiting = Some((id, w)),
            done @ DriverEvent::TurnFinished { .. } => break done,
            _ => {}
        }
    };
    assert_eq!(waiting, Some(("k".into(), true)), "没发成的插话要退回");
    assert!(matches!(
        done,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            ..
        }
    ));
}

#[tokio::test]
async fn acp_manual_approval_and_question_hold_permission_reply_gate() {
    use std::sync::Arc;

    use mesh_protocol::ApprovalDecision;

    use super::conn::{AcpState, PendingApproval, StubAdapter};
    use super::question_flow::PendingQuestion;
    use super::session::AcpSession;
    use crate::test_support::duplex_rpc;

    let (rpc, _inbound, mut peer) = duplex_rpc(4096);
    let (state, _events) = AcpState::for_test(Arc::new(StubAdapter), PermissionMode::Ask, None);
    let turn = state.flags.try_begin_turn().expect("begin");
    let session = AcpSession::from_state_for_test(Arc::clone(&state));

    let approval_id = state
        .approvals
        .insert_if(
            || true,
            PendingApproval {
                preview: None,
                rpc: Arc::clone(&rpc),
                rpc_id: json!(201),
                allow_option_id: Some("allow".into()),
                allow_is_always: false,
                deny_option_id: Some("deny".into()),
                turn_gen: Some(turn),
            },
        )
        .await
        .expect("insert approval");
    let question_id = state
        .questions
        .insert_if(
            || true,
            PendingQuestion::Interaction {
                rpc: Arc::clone(&rpc),
                rpc_id: json!(202),
                item: crate::acp::elicitation::parse_interaction_question(&serde_json::json!({"toolCall":{"toolCallId":"interaction_a"},"options":[{"optionId":"opt-a","name":"A"}]})).expect("item"),
                turn_gen: Some(turn),
            },
        )
        .await
        .expect("insert question");

    let gate = state.permission_reply_gate.lock().await;
    let a_fut = session.respond_approval(&approval_id, ApprovalDecision::Allow);
    tokio::pin!(a_fut);
    tokio::select! { biased;
        _ = &mut a_fut => panic!("持有 permission_reply_gate 期间手动审批不得绕过"),
        _ = std::future::ready(()) => {}
    }
    drop(gate);
    a_fut.await.expect("approval reply ok");
    assert_eq!(peer.recv().await["id"], 201);

    let gate = state.permission_reply_gate.lock().await;
    let answers = [crate::question::answer("interaction_a", &["opt-a"], "")];
    let q_fut = session.respond_question(&question_id, &answers);
    tokio::pin!(q_fut);
    tokio::select! { biased;
        _ = &mut q_fut => panic!("持有 permission_reply_gate 期间手动提问回答不得绕过"),
        _ = std::future::ready(()) => {}
    }
    drop(gate);
    q_fut.await.expect("question reply ok");
    assert_eq!(peer.recv().await["id"], 202);
    rpc.shutdown().await;
}

#[tokio::test]
async fn queued_model_change_does_not_reach_frozen_prompt() {
    let (session, state, mut rx, mut peer, _) = setup_pair(PermissionMode::Auto, false).await;
    let gate = state.ready_gate.lock().await;
    session
        .send_turn(TurnInput::text("本轮"))
        .await
        .expect("send");
    session
        .set_model("model-beta", None, false, false, None)
        .await
        .expect("model");
    drop(gate);
    let request = peer.recv().await;
    assert_eq!(request["method"], "session/prompt");
    peer.send(&json!({"id":request["id"],"result":{"stopReason":"end_turn"}}))
        .await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
    session
        .send_turn(TurnInput::text("下轮"))
        .await
        .expect("send");
    let request = peer.recv().await;
    assert_eq!(request["params"]["modelId"], "model-beta");
}

fn message(text: &str) -> Value {
    json!({"method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}})
}

#[tokio::test]
async fn updates_after_last_response_are_not_delivered() {
    let (session, _, mut rx, mut peer, _) = setup_pair(PermissionMode::Auto, true).await;
    session
        .send_turn(TurnInput::text("main"))
        .await
        .expect("send");
    let main = peer.recv().await;
    session
        .steer(&TurnInput::text("steer"))
        .await
        .expect("send steer");
    let steer = peer.recv().await;
    let response = |req: &Value| json!({"id":req["id"],"result":{"stopReason":"end_turn"}});
    let late_usage = json!({"method":"session/update","params":{"sessionId":"sid-1","update":{"sessionUpdate":"usage_update","used":500000,"size":1048576}}});
    peer.send_raw(&format!(
        "{}\n{}\n{}\n{}\n{}\n",
        response(&main),
        message("before"),
        response(&steer),
        message("after"),
        late_usage
    ))
    .await;
    assert!(matches!(recv_event(&mut rx).await,DriverEvent::TextDelta{text} if text=="before"));
    let end = recv_event(&mut rx).await;
    assert!(
        matches!(end, DriverEvent::TurnFinished { ok: true, .. }),
        "{end:?}"
    );
}

#[tokio::test]
async fn retry_cannot_overtake_newer_correction() {
    let (session, _, mut rx, mut peer, _) = setup_pair(PermissionMode::Auto, true).await;
    session
        .send_turn(TurnInput::text("main"))
        .await
        .expect("send");
    let main = peer.recv().await;
    session.steer(&TurnInput::text("A")).await.expect("send A");
    let first = peer.recv().await;
    peer.send(&json!({"id":first["id"],"error":{"code":-32000,"message":INTERACTION_BLOCKED_ERR}}))
        .await;
    peer.send(&message("ready")).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TextDelta { .. }
    ));
    let submit = async {
        session.steer(&TurnInput::text("B")).await.expect("send B");
    };
    let accept = async {
        for expected in ["A", "B"] {
            let req = peer.recv().await;
            assert_eq!(req["params"]["prompt"][0]["text"], expected);
            peer.send(&json!({"id":req["id"],"result":{"stopReason":"end_turn"}}))
                .await;
        }
    };
    tokio::join!(submit, accept);
    peer.send(&json!({"id":main["id"],"result":{"stopReason":"end_turn"}}))
        .await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TurnFinished { ok: true, .. }
    ));
}

#[tokio::test]
async fn failed_steer_preserves_settled_main_usage() {
    let (session, _, mut rx, mut peer, _) = setup_pair(PermissionMode::Auto, true).await;
    session
        .send_turn(TurnInput::text("main"))
        .await
        .expect("send");
    let main = peer.recv().await;
    session
        .steer(&TurnInput::text("extra"))
        .await
        .expect("steer");
    let steer = peer.recv().await;
    peer.send(&json!({"id":main["id"],"result":{"stopReason":"end_turn","usage":{"inputTokens":1200,"outputTokens":30}}})).await;
    peer.send(&message("steering")).await;
    assert!(matches!(
        recv_event(&mut rx).await,
        DriverEvent::TextDelta { .. }
    ));
    peer.send(&json!({"id":steer["id"],"error":{"code":-32000,"message":"rate limit exceeded"}}))
        .await;
    let end = recv_event(&mut rx).await;
    assert!(
        matches!(end,DriverEvent::TurnFinished{ok:false,usage:Some(ref u),..} if u.total_tokens==1230),
        "{end:?}"
    );
}
