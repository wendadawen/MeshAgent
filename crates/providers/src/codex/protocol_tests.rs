//! Phase 3-B1 Codex 协议盲区补齐与 Fast Mode / 实时输出单元测试。
//! 全部使用内存双向流与纯函数，无外部重进程、无固定 `sleep` 同步。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{ApprovalDecision, ErrorCode, PermissionMode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::mpsc;

use super::conn::{CodexState, LiveCodex, pump_inbound};
use super::elicitation::{
    CodexApprovalKind, parse_mcp_elicitation_request, parse_permissions_request, reply_for_cancel,
    reply_for_decision,
};
use super::error_map::{classify_codex_error, parse_turn_completed_classified};
use super::session::CodexSession;
use crate::stdio::jsonrpc::JsonRpcClient;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, DriverSession};

pub(super) async fn setup_duplex() -> (
    CodexSession,
    mpsc::UnboundedReceiver<DriverEvent>,
    BufReader<DuplexStream>,
) {
    let (state, events) = CodexState::for_test();
    let (io, peer) = tokio::io::duplex(8192);
    let (r, w) = tokio::io::split(io);
    let (ch, frames) = NdjsonChannel::from_streams(w, r);
    let (rpc, inbound) = JsonRpcClient::new(ch, frames);
    let rpc = Arc::new(rpc);
    let state = Arc::new(state);
    tokio::spawn(pump_inbound(Arc::clone(&state), Arc::clone(&rpc), inbound));
    state
        .conn
        .set(Arc::new(LiveCodex {
            rpc,
            thread_id: "thr-1".into(),
        }))
        .await;
    (
        CodexSession::from_state_for_test(state),
        events,
        BufReader::new(peer),
    )
}

pub(super) async fn send_frame(peer: &mut BufReader<DuplexStream>, value: Value) {
    tokio::time::timeout(
        Duration::from_secs(2),
        peer.get_mut().write_all(format!("{value}\n").as_bytes()),
    )
    .await
    .expect("写入入站帧超时")
    .expect("写入入站帧失败");
}

pub(super) async fn recv_frame(peer: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(2), peer.read_line(&mut line))
        .await
        .expect("读取出站帧超时")
        .expect("读取出站帧失败");
    serde_json::from_str(&line).expect("解析 JSON-RPC 帧失败")
}

pub(super) async fn recv_event(events: &mut mpsc::UnboundedReceiver<DriverEvent>) -> DriverEvent {
    tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("等待事件超时")
        .expect("事件通道已关闭")
}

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
        let got = classify_codex_error(Some(&err), None);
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
        let got = classify_codex_error(Some(&err), None);
        assert_eq!(got.code, ErrorCode::AgentConnection, "err={err}");
        assert!(!got.reset_thread);
    }

    // 其他错误保留 detail 归入 TurnFailed。
    let other = classify_codex_error(
        Some(&json!({ "codexErrorInfo": "contextWindowExceeded", "message": "too long" })),
        None,
    );
    assert_eq!(other.code, ErrorCode::TurnFailed);
    assert_eq!(other.detail, "too long");
    assert!(!other.reset_thread);

    // 损坏历史（含内嵌 JSON 错误）触发重置标记。
    let nested = r#"{"error":{"code":"invalid_encrypted_content","message":"bad cipher"}}"#;
    let corrupt = classify_codex_error(Some(&json!({ "message": nested })), None);
    assert!(corrupt.reset_thread);
    assert_eq!(corrupt.code, ErrorCode::TurnFailed);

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
    let (session, mut events, mut peer) = setup_duplex().await;
    *session.state().external_id.lock().await = Some("thr-1".into());
    session.begin_turn_for_test("turn-bad").await;

    // 同一轮先后在 error 与 turn/completed 上报坏历史，仅发一次 SessionReset。
    send_frame(
        &mut peer,
        json!({
            "method": "error",
            "params": {
                "threadId": "thr-1",
                "turnId": "turn-bad",
                "willRetry": false,
                "error": { "message": "invalid_encrypted_content" }
            }
        }),
    )
    .await;
    send_frame(
        &mut peer,
        json!({
            "method": "turn/completed",
            "params": {
                "threadId": "thr-1",
                "turn": {
                    "id": "turn-bad",
                    "status": "failed",
                    "error": { "codexErrorInfo": "invalid_encrypted_content", "message": "decrypt fail" }
                }
            }
        }),
    )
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
    let (mut state, mut events) = CodexState::for_test();
    state.mcp_servers.push(mesh_protocol::ExternalMcpServer {
        name: "secret-mcp".into(),
        command: "npx".into(),
        args: Vec::new(),
        env: vec![("API_TOKEN".into(), "super-secret-xyz".into())],
    });
    let state = Arc::new(state);
    let (client_io, server_io) = tokio::io::duplex(8192);
    let (cr, cw) = tokio::io::split(client_io);
    let (ch, raw_rx) = NdjsonChannel::from_streams(cw, cr);
    let (rpc, inbound_rx) = JsonRpcClient::new(ch, raw_rx);
    let rpc = Arc::new(rpc);
    state
        .conn
        .set(Arc::new(LiveCodex {
            rpc: Arc::clone(&rpc),
            thread_id: "thr-1".into(),
        }))
        .await;
    *state.external_id.lock().await = Some("thr-1".into());
    tokio::spawn(pump_inbound(
        Arc::clone(&state),
        Arc::clone(&rpc),
        inbound_rx,
    ));
    let session = CodexSession::from_state_for_test(state);
    let mut peer = BufReader::new(server_io);
    session.begin_turn_for_test("turn-bad2").await;

    // 1. 先收到带坏历史标记与密钥回显的 error 通知。
    send_frame(
        &mut peer,
        json!({
            "method": "error",
            "params": {
                "threadId": "thr-1",
                "turnId": "turn-bad2",
                "willRetry": false,
                "error": { "message": "invalid_encrypted_content token=super-secret-xyz" }
            }
        }),
    )
    .await;
    // 2. 随后 turn/completed 仅返回泛化错误，仍须沿用 reset_thread 拆链并脱敏。
    send_frame(
        &mut peer,
        json!({
            "method": "turn/completed",
            "params": {
                "threadId": "thr-1",
                "turn": {
                    "id": "turn-bad2",
                    "status": "failed",
                    "error": { "message": "generic failed super-secret-xyz" }
                }
            }
        }),
    )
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
    let (session, mut events, mut peer) = setup_duplex().await;
    *session.state().permission.lock().await = PermissionMode::Ask;
    session.begin_turn_for_test("turn-1").await;

    // URL 模式 elicitation 即使缺 turnId 也直接回 cancel（绝不 decline）。
    send_frame(
        &mut peer,
        json!({
            "id": 10,
            "method": "mcpServer/elicitation/request",
            "params": { "threadId": "thr-1", "mode": "url", "serverName": "web", "url": "https://a.test" }
        }),
    )
    .await;
    let resp = recv_frame(&mut peer).await;
    assert_eq!(resp["id"], 10);
    assert_eq!(resp["result"], json!({ "action": "cancel" }));

    // 省略 turnId 的确认型 elicitation：路由到活跃轮次，用户拒绝后仍回 cancel。
    send_frame(
        &mut peer,
        json!({
            "id": 11,
            "method": "mcpServer/elicitation/request",
            "params": { "threadId": "thr-1", "mode": "form", "serverName": "linear", "message": "继续？" }
        }),
    )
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
    let resp = recv_frame(&mut peer).await;
    assert_eq!(resp["id"], 11);
    assert_eq!(resp["result"], json!({ "action": "cancel" }));

    // item/permissions/requestApproval 走现有审批闭环。
    let perms = json!({ "fileSystem": { "write": ["/tmp/out"] } });
    send_frame(
        &mut peer,
        json!({
            "id": 12,
            "method": "item/permissions/requestApproval",
            "params": { "threadId": "thr-1", "turnId": "turn-1", "permissions": perms, "reason": "写产物" }
        }),
    )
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
    let resp = recv_frame(&mut peer).await;
    assert_eq!(resp["id"], 12);
    assert_eq!(
        resp["result"],
        json!({ "permissions": perms, "scope": "turn" })
    );
}
