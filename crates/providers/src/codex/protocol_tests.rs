//! Codex 协议适配、Fast Mode 与实时命令输出单元测试。
//! 全部使用内存双向流与纯函数，无外部重进程、无固定 `sleep` 同步。

use mesh_protocol::{ApprovalDecision, ErrorCode, PermissionMode};
use serde_json::json;

use super::conn::CodexState;
use super::elicitation::{
    CodexApprovalKind, parse_mcp_elicitation_request, parse_permissions_request, reply_for_cancel,
    reply_for_decision,
};
use super::error_map::{
    classify_codex_error, parse_error_notification, parse_turn_completed_classified,
};
use super::session::CodexSession;
use crate::test_support::recv_event;
use crate::traits::{DriverEvent, DriverSession, TurnInput};

#[test]
fn classifies_codex_error_info_variants_and_corrupted_history() {
    // 限流：字符串、tooManyRequests、429 对象形态、共享额度文案。
    for err in [
        json!({ "codexErrorInfo": "usageLimitExceeded", "message": "Try again at 3:37 PM." }),
        json!({ "codexErrorInfo": "tooManyRequests", "message": "rate hit" }),
        json!({
            "codexErrorInfo": { "responseTooManyFailedAttempts": { "httpStatusCode": 429 } },
            "message": "too many retries"
        }),
        json!({ "message": "User has reached their Subscription Sharing usage limit" }),
    ] {
        let got = classify_codex_error(&err);
        assert_eq!(got.code, ErrorCode::RateLimited, "err={err}");
        assert!(!got.reset_thread);
    }

    // 连接与认证错误。
    for err in [
        json!({ "codexErrorInfo": { "httpConnectionFailed": { "httpStatusCode": null } }, "message": "network down" }),
        json!({ "codexErrorInfo": "responseStreamDisconnected", "message": "eof" }),
        json!({ "codexErrorInfo": "unauthorized", "message": "token expired" }),
        json!({ "codexErrorInfo": { "other": { "httpStatusCode": 401 } }, "message": "401" }),
    ] {
        let got = classify_codex_error(&err);
        assert_eq!(got.code, ErrorCode::AgentConnection, "err={err}");
        assert!(!got.reset_thread);
    }

    // 其他错误保留 detail 归入 TurnFailed。
    let other = classify_codex_error(&json!({
        "codexErrorInfo": "contextWindowExceeded",
        "message": "too long"
    }));
    assert_eq!(other.code, ErrorCode::TurnFailed);
    assert_eq!(other.detail, "too long");
    assert!(!other.reset_thread);

    // 损坏历史（含内嵌 JSON 错误）触发重置标记。
    let nested = r#"{"error":{"code":"invalid_encrypted_content","message":"bad cipher"}}"#;
    let corrupt = classify_codex_error(&json!({ "message": nested }));
    assert!(corrupt.reset_thread);
    assert_eq!(corrupt.code, ErrorCode::TurnFailed);

    // JSON null error 必须被过滤，不产生伪失败对象。
    assert_eq!(
        parse_turn_completed_classified(&json!({ "turn": { "status": "failed", "error": null } })),
        (false, false, None)
    );
    assert_eq!(
        parse_error_notification(&json!({ "willRetry": false, "error": null })),
        None
    );

    let (ok, interrupted, classified) = parse_turn_completed_classified(&json!({
        "turn": {
            "status": "failed",
            "error": { "codexErrorInfo": "usageLimitExceeded", "message": "quota hit" }
        }
    }));
    assert!(!ok && !interrupted);
    assert_eq!(
        classified.map(|c| (c.code, c.detail)),
        Some((ErrorCode::RateLimited, "quota hit".into()))
    );
}

#[tokio::test]
async fn invalid_encrypted_content_resets_thread_once_and_detaches_conn() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("thr-1").await;
    *session.state().external_id.lock().await = Some("thr-1".into());
    session.begin_turn_for_test("turn-bad").await;

    // 同一轮先后在 error 与 turn/completed 上报坏历史，仅发一次 SessionReset。
    peer.send(&json!({
        "method": "error",
        "params": {
            "threadId": "thr-1",
            "turnId": "turn-bad",
            "willRetry": false,
            "error": { "message": "invalid_encrypted_content" }
        }
    }))
    .await;
    peer.send(&json!({
        "method": "turn/completed",
        "params": {
            "threadId": "thr-1",
            "turn": {
                "id": "turn-bad",
                "status": "failed",
                "error": { "codexErrorInfo": "invalid_encrypted_content", "message": "decrypt fail" }
            }
        }
    }))
    .await;

    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::SessionReset { .. }
    ));
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: false,
            error: Some(_),
            ..
        }
    ));
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::ProcessStateChanged { alive: false }
    ));
    assert!(session.state().external_id.lock().await.is_none());
    assert!(session.state().conn.get().await.is_none());
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn error_reset_flag_persists_into_generic_turn_completed_and_redacts_secrets() {
    let (mut state, events) = CodexState::for_test();
    state.mcp_servers.push(mesh_protocol::ExternalMcpServer {
        name: "secret-mcp".into(),
        command: "npx".into(),
        args: Vec::new(),
        env: vec![("API_TOKEN".into(), "super-secret-xyz".into())],
    });
    let (session, mut events, mut peer) =
        CodexSession::attach_duplex_for_test(state, events, "thr-1").await;
    *session.state().external_id.lock().await = Some("thr-1".into());
    session.begin_turn_for_test("turn-bad2").await;

    // 1. 先收到带坏历史标记与密钥回显的 error 通知。
    peer.send(&json!({
        "method": "error",
        "params": {
            "threadId": "thr-1",
            "turnId": "turn-bad2",
            "willRetry": false,
            "error": { "message": "invalid_encrypted_content token=super-secret-xyz" }
        }
    }))
    .await;
    // 2. 随后 turn/completed 仅返回泛化错误，仍须沿用 reset_thread 拆链并脱敏。
    peer.send(&json!({
        "method": "turn/completed",
        "params": {
            "threadId": "thr-1",
            "turn": {
                "id": "turn-bad2",
                "status": "failed",
                "error": { "message": "generic failed super-secret-xyz" }
            }
        }
    }))
    .await;

    match recv_event(&mut events).await {
        DriverEvent::SessionReset { reason } => {
            assert!(!reason.contains("super-secret-xyz"));
            assert!(reason.contains("***"));
        }
        other => panic!("期望脱敏后的 SessionReset，实际 {other:?}"),
    }
    match recv_event(&mut events).await {
        DriverEvent::TurnFinished {
            ok: false,
            error: Some(err),
            ..
        } => {
            assert!(!err.detail.contains("super-secret-xyz"));
            assert!(err.detail.contains("***"));
        }
        other => panic!("期望脱敏后的 TurnFinished，实际 {other:?}"),
    }
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::ProcessStateChanged { alive: false }
    ));
    assert!(session.state().conn.get().await.is_none());
}

#[test]
fn elicitation_never_returns_decline_and_permissions_maps_correctly() {
    let url_req = json!({ "mode": "url", "serverName": "browser", "url": "https://example.com" });
    let (parsed, accept_reply) = parse_mcp_elicitation_request(&url_req);
    assert!(accept_reply.is_none());
    assert_eq!(parsed.tool_name, "mcp");
    let kind = CodexApprovalKind::McpElicitation {
        accept_reply: json!({ "action": "cancel" }),
    };
    assert_eq!(
        reply_for_decision(&kind, ApprovalDecision::Allow),
        json!({ "action": "cancel" })
    );
    assert_eq!(
        reply_for_decision(&kind, ApprovalDecision::Deny),
        json!({ "action": "cancel" })
    );
    assert_eq!(reply_for_cancel(&kind), json!({ "action": "cancel" }));

    let required_missing = json!({
        "mode": "form",
        "serverName": "db",
        "message": "Enter token",
        "requestedSchema": {
            "properties": { "token": { "type": "string" } },
            "required": ["token"]
        }
    });
    assert!(parse_mcp_elicitation_request(&required_missing).1.is_none());

    let confirm_req = json!({
        "mode": "form",
        "serverName": "gh",
        "message": "Allow ChatGPT to use GitHub?",
        "requestedSchema": {
            "properties": {
                "choice": { "type": "string", "enum": ["once", "always"] }
            },
            "required": ["choice"]
        }
    });
    let (parsed_confirm, accept_reply) = parse_mcp_elicitation_request(&confirm_req);
    let accept_reply = accept_reply.expect("应可构造 accept 回包");
    assert!(parsed_confirm.summary.starts_with("GitHub:"));
    let confirm_kind = CodexApprovalKind::McpElicitation { accept_reply };
    assert_eq!(
        reply_for_decision(&confirm_kind, ApprovalDecision::Allow),
        json!({ "action": "accept", "content": { "choice": "once" } })
    );
    assert_eq!(
        reply_for_decision(&confirm_kind, ApprovalDecision::Deny),
        json!({ "action": "cancel" })
    );

    let (perm_parsed, requested) = parse_permissions_request(&json!({
        "reason": "需要读取额外目录",
        "permissions": { "fileSystem": { "read": ["/etc"] }, "network": { "enabled": true } }
    }));
    assert_eq!(perm_parsed.tool_name, "permissions");
    assert!(perm_parsed.summary.contains("网络访问"));
    let perm_kind = CodexApprovalKind::Permissions {
        requested: requested.clone(),
    };
    assert_eq!(
        reply_for_decision(&perm_kind, ApprovalDecision::Allow),
        json!({ "permissions": requested, "scope": "turn" })
    );
    assert_eq!(
        reply_for_decision(&perm_kind, ApprovalDecision::Deny),
        json!({ "permissions": {}, "scope": "turn" })
    );
    assert_eq!(
        reply_for_cancel(&perm_kind),
        json!({ "permissions": {}, "scope": "turn" })
    );
}

#[tokio::test]
async fn reverse_requests_elicitation_and_permissions_roundtrip_cleanly() {
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("thr-1").await;
    *session.state().permission.lock().await = PermissionMode::Ask;
    session.begin_turn_for_test("turn-1").await;

    // URL 模式 elicitation 即使缺 turnId 也直接回 cancel（绝不 decline）。
    peer.send(&json!({
        "id": 10,
        "method": "mcpServer/elicitation/request",
        "params": { "threadId": "thr-1", "mode": "url", "serverName": "web", "url": "https://a.test" }
    }))
    .await;
    let resp = peer.recv().await;
    assert_eq!(resp["id"], 10);
    assert_eq!(resp["result"], json!({ "action": "cancel" }));

    // 省略 turnId 的确认型 elicitation：路由到活跃轮次，用户拒绝后仍回 cancel。
    peer.send(&json!({
        "id": 11,
        "method": "mcpServer/elicitation/request",
        "params": { "threadId": "thr-1", "mode": "form", "serverName": "linear", "message": "继续？" }
    }))
    .await;
    let DriverEvent::ApprovalRequested {
        approval_id,
        tool_name,
        ..
    } = recv_event(&mut events).await
    else {
        panic!("应收到 elicitation 审批请求");
    };
    assert_eq!(tool_name, "mcp");
    session
        .respond_approval(&approval_id, ApprovalDecision::Deny)
        .await
        .expect("响应拒绝");
    let resp = peer.recv().await;
    assert_eq!(resp["id"], 11);
    assert_eq!(resp["result"], json!({ "action": "cancel" }));

    // item/permissions/requestApproval 走现有审批闭环。
    let perms = json!({ "fileSystem": { "write": ["/tmp/out"] } });
    peer.send(&json!({
        "id": 12,
        "method": "item/permissions/requestApproval",
        "params": { "threadId": "thr-1", "turnId": "turn-1", "permissions": perms, "reason": "写产物" }
    }))
    .await;
    let DriverEvent::ApprovalRequested {
        approval_id,
        tool_name,
        ..
    } = recv_event(&mut events).await
    else {
        panic!("应收到 permissions 审批请求");
    };
    assert_eq!(tool_name, "permissions");
    session
        .respond_approval(&approval_id, ApprovalDecision::Allow)
        .await
        .expect("响应允许");
    let resp = peer.recv().await;
    assert_eq!(resp["id"], 12);
    assert_eq!(
        resp["result"],
        json!({ "permissions": perms, "scope": "turn" })
    );
}

#[tokio::test]
async fn cancelled_turn_after_session_reset_still_detaches_and_turn_start_rejection_classifies() {
    // 1) 中途已因坏历史发出 SessionReset，即使终态为 interrupted/cancelled 也必须强制拆链。
    let (session, mut events, mut peer) = CodexSession::setup_duplex_for_test("thr-bad").await;
    *session.state().external_id.lock().await = Some("thr-bad".into());
    session.begin_turn_for_test("turn-x").await;
    peer.send(&json!({
        "method": "error",
        "params": {
            "threadId": "thr-bad",
            "turnId": "turn-x",
            "willRetry": false,
            "error": { "message": "invalid_encrypted_content" }
        }
    }))
    .await;
    peer.send(&json!({
        "method": "turn/completed",
        "params": { "threadId": "thr-bad", "turn": { "id": "turn-x", "status": "interrupted" } }
    }))
    .await;
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::SessionReset { .. }
    ));
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::TurnFinished {
            ok: false,
            interrupted: true,
            error: None,
            ..
        }
    ));
    assert!(matches!(
        recv_event(&mut events).await,
        DriverEvent::ProcessStateChanged { alive: false }
    ));
    assert!(session.state().conn.get().await.is_none());

    // 2) turn/start 远端拒绝接入 classify_codex_error（限流归 RateLimited 且保持连接存活）。
    let (s2, mut ev2, mut peer2) = CodexSession::setup_duplex_for_test("thr-ok").await;
    s2.send_turn(TurnInput::text("hi")).await.expect("send");
    let req = peer2.recv().await;
    assert_eq!(req["method"], "turn/start");
    peer2
        .send(&json!({
            "id": req["id"],
            "error": { "code": -32000, "message": "rate limit exceeded" }
        }))
        .await;
    match recv_event(&mut ev2).await {
        DriverEvent::TurnFinished {
            ok: false,
            error: Some(err),
            ..
        } => assert_eq!(err.code, ErrorCode::RateLimited),
        other => panic!("期望 RateLimited，实际 {other:?}"),
    }
    assert!(s2.state().conn.get_alive().await.is_some());
}
