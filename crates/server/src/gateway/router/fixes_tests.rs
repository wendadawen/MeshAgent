//! 网关路由安全与边界修复回归测试（BUG-116/117/578/579/580/583/890/914/921）。

use std::collections::BTreeMap;

use mesh_protocol::{
    ApprovalDecision, Command, ErrorCode, ExternalMcpServer, ImageAttachment, ModelSelection,
    PermissionMode, ProviderKind, RpcResult,
};

use super::dispatch;
use super::session::validate::{MAX_MESSAGE_IMAGES_BASE64_BYTES, MAX_MESSAGE_TEXT_BYTES};
use crate::gateway::auth::Principal;
use crate::gateway::tests::{
    new_test_child, new_test_session, pair_link, seed_session, test_app_state,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn err_code(res: RpcResult) -> Option<ErrorCode> {
    match res {
        RpcResult::Err(err) => Some(err.code),
        RpcResult::Ok(_) => None,
    }
}

#[tokio::test]
async fn send_message_validates_images_and_bounds_aligned_with_frame_budget() -> TestResult {
    const {
        assert!(
            MAX_MESSAGE_IMAGES_BASE64_BYTES + MAX_MESSAGE_TEXT_BYTES * 6
                < 32 * 1024 * 1024 - 64 * 1024
        );
    }
    let (_dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };
    let session = new_test_session(&state).await;
    let send = |text: String, images: Vec<ImageAttachment>| {
        dispatch(
            &state,
            uuid::Uuid::nil(),
            Some(&principal),
            "local",
            Command::SendMessage {
                turn_id: None,
                session_id: session.id.clone(),
                text,
                images,
                steer: false,
                idempotency_key: None,
            },
        )
    };
    let good_b64 = "iVBORw0KGgo=";
    for bad in [
        ImageAttachment {
            name: "empty.png".into(),
            mime_type: "image/png".into(),
            data_base64: String::new(),
        },
        ImageAttachment {
            name: "zero.png".into(),
            mime_type: "image/png".into(),
            data_base64: "   ".into(),
        },
        ImageAttachment {
            name: "notb64.png".into(),
            mime_type: "image/png".into(),
            data_base64: "%%%invalid%%%".into(),
        },
        ImageAttachment {
            name: "xss.html".into(),
            mime_type: "text/html".into(),
            data_base64: good_b64.into(),
        },
        ImageAttachment {
            name: "crlf.png".into(),
            mime_type: "image/png\r\nX-Injected: 1".into(),
            data_base64: good_b64.into(),
        },
        ImageAttachment {
            name: "../escape.png".into(),
            mime_type: "image/png".into(),
            data_base64: good_b64.into(),
        },
        ImageAttachment {
            name: "nul\0.png".into(),
            mime_type: "image/png".into(),
            data_base64: good_b64.into(),
        },
    ] {
        assert_eq!(
            err_code(send(String::new(), vec![bad]).await),
            Some(ErrorCode::InvalidInput)
        );
    }
    assert_eq!(
        err_code(send("x".repeat(MAX_MESSAGE_TEXT_BYTES + 1), Vec::new()).await),
        Some(ErrorCode::InvalidInput)
    );
    let oversized_img = ImageAttachment {
        name: "huge.png".into(),
        mime_type: "image/png".into(),
        data_base64: "A".repeat(MAX_MESSAGE_IMAGES_BASE64_BYTES + 4),
    };
    assert_eq!(
        err_code(send(String::new(), vec![oversized_img]).await),
        Some(ErrorCode::InvalidInput)
    );
    Ok(())
}

#[tokio::test]
async fn child_model_changes_enforce_delegation_and_preserve_human_prefs() -> TestResult {
    let (_dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };
    let parent = new_test_session(&state).await;
    let child = new_test_child(&state, &parent.id).await;
    super::remember_session_model(&state, &parent).await;
    let before = state.settings.get().await.model_prefs;

    // 默认未授权任何 delegated_models 时，拒绝子会话改模型/切厂商。
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                Command::SetSessionModel {
                    session_id: child.id.clone(),
                    model: "mock-pro".into(),
                    effort: None,
                    fast: None,
                    thinking: None,
                    context_tier: None,
                },
            )
            .await
        ),
        Some(ErrorCode::Forbidden)
    );

    // 仅授权 mock-fast：拒绝未授权 mock-pro，放行 mock-fast 且绝不覆写人类全局 model_prefs。
    state
        .sessions
        .set_delegated_models(BTreeMap::from([(
            ProviderKind::Mock,
            vec!["mock-fast".into()],
        )]))
        .await;
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                Command::SwitchSessionAgent {
                    session_id: child.id.clone(),
                    provider: ProviderKind::Mock,
                    selection: ModelSelection {
                        model: Some("mock-pro".into()),
                        effort: None,
                        fast: false,
                        thinking: false,
                        context_tier: None,
                    },
                },
            )
            .await
        ),
        Some(ErrorCode::Forbidden)
    );
    let ok = dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::SetSessionModel {
            session_id: child.id.clone(),
            model: "mock-fast".into(),
            effort: None,
            fast: None,
            thinking: None,
            context_tier: None,
        },
    )
    .await;
    assert!(matches!(ok, RpcResult::Ok(_)));
    assert_eq!(state.settings.get().await.model_prefs, before);
    Ok(())
}

#[tokio::test]
async fn archived_sessions_reject_mutating_and_sandbox_creating_routes() -> TestResult {
    let (dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };
    let archived = seed_session("arch-gate", None, PermissionMode::Ask, true);
    state.store.save_session(&archived).await?;

    for cmd in [
        Command::SleepSession {
            session_id: archived.id.clone(),
        },
        Command::MarkSessionRead {
            updated_at: archived.updated_at,
            session_id: archived.id.clone(),
        },
        Command::CancelQueuedMessage {
            session_id: archived.id.clone(),
            queue_id: "q1".into(),
            idempotency_key: None,
        },
        Command::RespondApproval {
            session_id: archived.id.clone(),
            approval_id: "a1".into(),
            decision: ApprovalDecision::Allow,
            reason: None,
            idempotency_key: None,
        },
        Command::BgTaskStop {
            session_id: archived.id.clone(),
            task_id: "bg-123".into(),
        },
        Command::KillSessionProcess {
            session_id: archived.id.clone(),
            pid: 99999,
        },
        Command::WorkspaceListFiles {
            after: None,
            session_id: archived.id.clone(),
            path: None,
        },
    ] {
        assert_eq!(
            err_code(dispatch(&state, uuid::Uuid::nil(), Some(&principal), "local", cmd).await),
            Some(ErrorCode::SessionArchived)
        );
    }
    assert!(
        !dir.path
            .join("sessions")
            .join(&archived.id)
            .join("workspace")
            .exists(),
        "已归档会话不得落盘创建沙箱目录"
    );
    Ok(())
}

#[tokio::test]
async fn invalid_ids_and_case_insensitive_mcp_conflicts_return_invalid_input() -> TestResult {
    let (_dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };
    let huge_id = "s".repeat(4096);
    for bad_id in ["", "   ", "bad\0id", huge_id.as_str()] {
        for cmd in [
            Command::GetSession {
                session_id: bad_id.into(),
                limit: None,
            },
            Command::RevokeLink {
                link_id: bad_id.into(),
            },
            Command::DeleteExternalMcp {
                name: bad_id.into(),
            },
        ] {
            let res = dispatch(&state, uuid::Uuid::nil(), Some(&principal), "local", cmd).await;
            let RpcResult::Err(err) = res else {
                return Err("非法 ID 必须返回错误".into());
            };
            assert_eq!(err.code, ErrorCode::InvalidInput);
            assert!(err.detail.len() < 256, "错误详情不得回显超长原始 ID");
        }
    }

    // 超长标题拒绝（BUG-116）。
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                Command::CreateSession {
                    provider: ProviderKind::Mock,
                    selection: ModelSelection {
                        model: Some("mock-fast".into()),
                        effort: None,
                        fast: false,
                        thinking: false,
                        context_tier: None,
                    },
                    cwd: None,
                    title: Some("标".repeat(200)),
                    permission: None,
                    idempotency_key: None,
                },
            )
            .await
        ),
        Some(ErrorCode::InvalidInput)
    );

    // 外部 MCP 大小写不敏感冲突拒绝（BUG-580 / BUG-921）。
    let mk_mcp = |name: &str| Command::SaveExternalMcp {
        server: ExternalMcpServer {
            name: name.into(),
            command: "npx".into(),
            args: Vec::new(),
            env: Vec::new(),
        },
        previous_name: None,
    };
    assert!(matches!(
        dispatch(
            &state,
            uuid::Uuid::nil(),
            Some(&principal),
            "local",
            mk_mcp("MyMcp")
        )
        .await,
        RpcResult::Ok(_)
    ));
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                mk_mcp("mymcp")
            )
            .await
        ),
        Some(ErrorCode::InvalidInput)
    );
    Ok(())
}

#[tokio::test]
async fn fixes_v50_router_guards_archived_workspace_redeem_and_limits() -> TestResult {
    let (dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };
    let archived = seed_session("arch-ws6", None, PermissionMode::Ask, true);
    state.store.save_session(&archived).await?;

    // 已认证 Link 严禁兑换配对码（V50-402）。
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                Command::RedeemPairingCode {
                    code: "bad".into(),
                    link_name: "evil".into(),
                },
            )
            .await
        ),
        Some(ErrorCode::Forbidden)
    );

    // 6 个已归档会话 Workspace/Git 命令一律返 SessionArchived 且不重建沙箱（V50-616/V50-880/S2-110）。
    for cmd in [
        Command::WorkspaceReadFile {
            session_id: archived.id.clone(),
            path: "a.txt".into(),
        },
        Command::WorkspaceReadFileChunk {
            session_id: archived.id.clone(),
            path: "a.txt".into(),
            offset: 0,
            revision: None,
        },
        Command::WorkspaceReadLines {
            session_id: archived.id.clone(),
            path: "a.txt".into(),
            path_in_repo: false,
            rev: None,
            start: 1,
        },
        Command::WorkspaceSearchFiles {
            session_id: archived.id.clone(),
            query: "a".into(),
        },
        Command::WorkspaceGitGraph {
            session_id: archived.id.clone(),
            limit: None,
            branch: None,
            search: None,
            base_ref: None,
        },
        Command::WorkspaceGitDiff {
            session_id: archived.id.clone(),
            path: None,
            scope: mesh_protocol::GitDiffScope::Unstaged,
            path_in_repo: false,
            base_sha: None,
            head_sha: None,
        },
        Command::WorkspaceGitCommit {
            session_id: archived.id.clone(),
            sha: "HEAD".into(),
            path: None,
        },
    ] {
        assert_eq!(
            err_code(dispatch(&state, uuid::Uuid::nil(), Some(&principal), "local", cmd).await),
            Some(ErrorCode::SessionArchived)
        );
    }
    assert!(
        !dir.path
            .join("sessions")
            .join(&archived.id)
            .join("workspace")
            .exists()
    );

    // C1/BiDi/超长填充 ID、ReorderPinnedSessions、空白/控制符标题均返 InvalidInput（V50-618/S2-110）。
    let padded_bad = format!("{}a\r\n", " ".repeat(200));
    for bad in ["abc\u{0085}def", "abc\u{202E}def", padded_bad.as_str()] {
        assert_eq!(
            err_code(
                dispatch(
                    &state,
                    uuid::Uuid::nil(),
                    Some(&principal),
                    "local",
                    Command::GetSession {
                        session_id: bad.into(),
                        limit: None,
                    },
                )
                .await
            ),
            Some(ErrorCode::InvalidInput)
        );
    }
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                Command::ReorderPinnedSessions {
                    session_ids: vec!["bad\0id".into()],
                },
            )
            .await
        ),
        Some(ErrorCode::InvalidInput)
    );

    // RespondApproval reason / RespondQuestion answer 超限必须拒（S2-110 #2/#5）。
    let active = new_test_session(&state).await;
    let huge = "x".repeat(MAX_MESSAGE_TEXT_BYTES + 1);
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                Command::RespondApproval {
                    session_id: active.id.clone(),
                    approval_id: "ap1".into(),
                    decision: ApprovalDecision::Deny,
                    reason: Some(huge.clone()),
                    idempotency_key: None,
                },
            )
            .await
        ),
        Some(ErrorCode::InvalidInput)
    );
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                Command::RespondQuestion {
                    session_id: active.id.clone(),
                    question_id: "q1".into(),
                    answer: vec![mesh_protocol::QuestionAnswer {
                        item_id: "q".into(),
                        option_ids: vec![],
                        text: huge
                    }],
                    idempotency_key: None,
                },
            )
            .await
        ),
        Some(ErrorCode::InvalidInput)
    );
    Ok(())
}

#[tokio::test]
async fn reorder_pinned_caps_length_deduplicates_and_detached_writes_recheck_link() -> TestResult {
    let (_dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal {
        link_id: link.id.clone(),
    };
    let s1 = seed_session("pin-1", None, PermissionMode::Ask, false);
    let s2 = seed_session("pin-2", None, PermissionMode::Ask, false);
    state.store.save_session(&s1).await?;
    state.store.save_session(&s2).await?;
    let _ = state.sessions.pin_session(&s1.id, true).await?;
    let _ = state.sessions.pin_session(&s2.id, true).await?;

    // 超过 1024 条直接拒绝，不在路由层放大校验与内存分配。
    let too_many = vec![s1.id.clone(); 1025];
    assert_eq!(
        err_code(
            dispatch(
                &state,
                uuid::Uuid::nil(),
                Some(&principal),
                "local",
                Command::ReorderPinnedSessions {
                    session_ids: too_many,
                },
            )
            .await
        ),
        Some(ErrorCode::InvalidInput)
    );

    // 重复 ID（含前后空白差异）在路由层去重后正常重排。
    let reordered = dispatch(
        &state,
        uuid::Uuid::nil(),
        Some(&principal),
        "local",
        Command::ReorderPinnedSessions {
            session_ids: vec![
                s2.id.clone(),
                s2.id.clone(),
                format!(" {} ", s2.id),
                s1.id.clone(),
            ],
        },
    )
    .await;
    let RpcResult::Ok(reply) = reordered else {
        return Err("去重后的置顶重排应成功".into());
    };
    let mesh_protocol::Reply::Sessions { sessions } = *reply else {
        return Err("预期 Reply::Sessions".into());
    };
    let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, vec![s2.id.as_str(), s1.id.as_str()]);

    // 撤销 Link 后，脱钩写操作在执行落盘前必须复核并拒绝，不修改会话状态。
    let (admin, _) = pair_link(&state, "管理端").await;
    state.auth.revoke_link(&admin.id, &link.id).await?;
    assert_eq!(
        super::session::run_op(
            &state,
            &link.id,
            s1.id.clone(),
            super::SessionOp::Rename("不应该生效".into()),
        )
        .await
        .err()
        .map(|e| e.code),
        Some(ErrorCode::Unauthorized)
    );
    assert_eq!(
        super::session::reorder_pinned_sessions(&state, &link.id, vec![s1.id.clone()])
            .await
            .err()
            .map(|e| e.code),
        Some(ErrorCode::Unauthorized)
    );
    assert_eq!(
        super::spawn_archive(state.clone(), Some(link.id.clone()), s1.id.clone(), true)
            .await?
            .err()
            .map(|e| e.code),
        Some(ErrorCode::Unauthorized)
    );
    let stored = state.sessions.get_session(&s1.id).await?;
    assert_ne!(stored.title, "不应该生效");
    assert!(!stored.archived);
    Ok(())
}

/// 回包在断线时丢失，客户端用同一个键补发：只执行一次，并拿到第一次的结果。
#[tokio::test]
async fn resent_decisions_and_queue_actions_return_the_first_result() -> TestResult {
    use mesh_protocol::{Event, QuestionAnswer, Reply};

    let (_dir, state) = test_app_state().await?;
    let (link, _) = pair_link(&state, "测试端").await;
    let principal = Principal { link_id: link.id };
    let sid = new_test_session(&state).await.id;
    let mut events = state.sessions.subscribe();
    let call = |command: Command| {
        dispatch(
            &state,
            uuid::Uuid::nil(),
            Some(&principal),
            "local",
            command,
        )
    };
    let twice = |command: Command| async {
        let first = call(command.clone()).await;
        let second = call(command).await;
        assert_eq!(first, second);
        match first {
            RpcResult::Ok(reply) => Ok(*reply),
            RpcResult::Err(err) => Err(err.detail),
        }
    };
    let send = |text: &str, images: Vec<ImageAttachment>| Command::SendMessage {
        session_id: sid.clone(),
        text: text.into(),
        images,
        steer: false,
        turn_id: None,
        idempotency_key: None,
    };
    let key = |k: &str| Some(k.to_owned());

    call(send("[steps][ask_question]|[need_approval]|[slow]", vec![])).await;
    let (question, item) = crate::gateway::tests::within(async {
        loop {
            if let Ok(env) = events.recv().await
                && let Event::QuestionRequested { request } = env.event
            {
                break (request.id, request.items[0].id.clone());
            }
        }
    })
    .await;
    // 大于常规回包的图片：撤回结果也必须记得住。
    let image = ImageAttachment {
        name: "大图.png".into(),
        mime_type: "image/png".into(),
        data_base64: format!("iVBORw0KGgoA{}", "AAAA".repeat(300 * 1024)),
    };
    call(send("撤回我", vec![image.clone()])).await;
    call(send("先发我", vec![])).await;
    let queue = state.sessions.get_session_detail(&sid, None).await?.queue;
    let Reply::QueuedMessage { message } = twice(Command::CancelQueuedMessage {
        session_id: sid.clone(),
        queue_id: queue[0].id.clone(),
        idempotency_key: key("cancel"),
    })
    .await?
    else {
        return Err("撤回应带回原消息".into());
    };
    assert_eq!(
        (message.text.as_str(), &message.images),
        ("撤回我", &vec![image])
    );

    let answer = |text: &str| Command::RespondQuestion {
        session_id: sid.clone(),
        question_id: question.clone(),
        answer: vec![QuestionAnswer {
            item_id: item.clone(),
            option_ids: vec![],
            text: text.into(),
        }],
        idempotency_key: key("answer"),
    };
    assert_eq!(twice(answer("好")).await?, Reply::Ok);
    assert_eq!(
        err_code(call(answer("换个答案")).await),
        Some(ErrorCode::InvalidInput)
    );
    let approval = crate::gateway::tests::within(async {
        loop {
            if let Ok(env) = events.recv().await
                && let Event::ApprovalRequested { request } = env.event
            {
                break request.id;
            }
        }
    })
    .await;
    let approve = Command::RespondApproval {
        session_id: sid.clone(),
        approval_id: approval,
        decision: ApprovalDecision::Allow,
        reason: None,
        idempotency_key: key("approve"),
    };
    assert_eq!(twice(approve).await?, Reply::Ok);
    let promote = Command::PromoteQueuedMessage {
        session_id: sid.clone(),
        queue_id: queue[1].id.clone(),
        idempotency_key: key("promote"),
    };
    assert_eq!(
        twice(promote).await?,
        Reply::MessageAccepted { queued: false }
    );
    state.sessions.shutdown_all().await;
    Ok(())
}
