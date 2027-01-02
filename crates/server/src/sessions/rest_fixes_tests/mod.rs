//! `sessions` 剩余缺陷回归测试（一）：元数据校验、附件校验、置顶串行化、沙箱、异步提问与权限上限。

mod concurrency;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use mesh_protocol::{
    DecisionActor, Event, ImageAttachment, PermissionMode, ProviderKind, QuestionItem,
    QuestionRequest, QueuedMessage, SessionStatus,
};
use uuid::Uuid;

use crate::sessions::engine::Engine;
use crate::sessions::queue_state::QueueGate;
use crate::sessions::test_support::events::wait_event;
use crate::sessions::test_support::{TestHub, TestResult, mock_delegation_map};
use crate::sessions::{CreateChildParams, CreateSessionParams, SessionError};

pub(super) fn valid_png(name: &str) -> ImageAttachment {
    ImageAttachment {
        name: name.into(),
        mime_type: "image/png".into(),
        data_base64: "YWJj".into(),
    }
}

pub(super) fn create_params(provider: ProviderKind, title: Option<&str>) -> CreateSessionParams {
    CreateSessionParams {
        provider,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd: None,
        title: title.map(str::to_owned),
        permission: Some(PermissionMode::Auto),
    }
}

#[tokio::test]
async fn metadata_validation_rejects_oversized_title_archived_rename_and_bad_ids() -> TestResult {
    let hub = TestHub::with_mock("meta-val").await?;
    let m = &hub.manager;

    let long_title = "标".repeat(250);
    assert!(matches!(
        m.create_session(create_params(ProviderKind::Mock, Some(&long_title)))
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("正常")))
        .await?;
    assert!(matches!(
        m.rename_session(&s.id, &long_title).await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.rename_session("", "x").await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.get_session("bad\0id").await,
        Err(SessionError::InvalidInput(_))
    ));
    let huge_id = "x".repeat(400);
    assert!(matches!(
        m.get_session(&huge_id).await,
        Err(SessionError::InvalidInput(_))
    ));
    let missing_id = "m".repeat(200);
    match m.get_session(&missing_id).await {
        Err(SessionError::NotFound(detail)) => {
            assert!(detail.chars().count() <= 129, "NotFound 详情应有界截断");
        }
        other => return Err(format!("预期截断 NotFound，实际: {other:?}").into()),
    }

    m.archive_session(&s.id, true).await?;
    assert!(matches!(
        m.rename_session(&s.id, "试图篡改归档标题").await,
        Err(SessionError::Archived)
    ));
    assert_eq!(m.get_session(&s.id).await?.title, "正常");
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn send_message_validates_images_and_blocks_forged_blob_refs() -> TestResult {
    let hub = TestHub::with_mock("img-val").await?;
    let m = &hub.manager;
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("图片校验")))
        .await?;

    let bad_cases = vec![
        ImageAttachment {
            name: "forged.png".into(),
            mime_type: "image/png".into(),
            data_base64: format!("mesh-blob:sha256:{}", "a".repeat(64)),
        },
        ImageAttachment {
            name: "empty.png".into(),
            mime_type: "image/png".into(),
            data_base64: String::new(),
        },
        ImageAttachment {
            name: "badmime.png".into(),
            mime_type: "text/html\r\nX-Inject: 1".into(),
            data_base64: "YWJj".into(),
        },
        ImageAttachment {
            name: "folded.png".into(),
            mime_type: "image/png".into(),
            data_base64: "YW\nJj".into(),
        },
        ImageAttachment {
            name: "../escape.png".into(),
            mime_type: "image/png".into(),
            data_base64: "YWJj".into(),
        },
        ImageAttachment {
            name: "nul\0.png".into(),
            mime_type: "image/png".into(),
            data_base64: "YWJj".into(),
        },
    ];
    for bad in bad_cases {
        let res = m.send_message(&s.id, "", vec![bad], false).await;
        assert!(
            matches!(res, Err(SessionError::InvalidInput(_))),
            "非法图片应返回 InvalidInput，实际: {res:?}"
        );
    }
    let oversized_text = "文".repeat(1024 * 1024);
    assert!(matches!(
        m.send_message(&s.id, &oversized_text, Vec::new(), false)
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    let mut rx = m.subscribe();
    m.send_message(&s.id, "ok", vec![valid_png("good.png")], false)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn concurrent_reorder_pinned_sessions_keeps_unique_descending_pinned_at() -> TestResult {
    let hub = TestHub::with_mock("pin-order").await?;
    let m = &hub.manager;
    let mut ids = Vec::new();
    for i in 0..4 {
        let s = m
            .create_session(create_params(ProviderKind::Mock, Some(&format!("p{i}"))))
            .await?;
        m.pin_session(&s.id, true).await?;
        ids.push(s.id);
    }
    let mut rev = ids.clone();
    rev.reverse();
    let (r1, r2) = tokio::join!(
        m.reorder_pinned_sessions(&ids),
        m.reorder_pinned_sessions(&rev)
    );
    let _ = (r1?, r2?);
    let mut listed = m.list_sessions(false).await?;
    listed.retain(|s| s.pinned_at.is_some());
    listed.sort_by_key(|a| std::cmp::Reverse(a.pinned_at));
    let stamps: Vec<i64> = listed.iter().filter_map(|s| s.pinned_at).collect();
    assert_eq!(stamps.len(), 4);
    for pair in stamps.windows(2) {
        assert!(
            pair[0] > pair[1],
            "pinned_at 必须严格递减无重复: {stamps:?}"
        );
    }
    let got_ids: Vec<String> = listed.into_iter().map(|s| s.id).collect();
    assert!(
        got_ids == ids || got_ids == rev,
        "不应出现混合脏序: {got_ids:?}"
    );
    m.shutdown_all().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn resolve_working_dir_rejects_symlinked_sessions_dir() -> TestResult {
    let hub = TestHub::with_mock("symlink-sandbox").await?;
    let outside = hub.work_dir.join("outside-target");
    tokio::fs::create_dir_all(&outside).await?;
    let sessions_link = hub.work_dir.join("data-root").join("sessions");
    tokio::fs::create_dir_all(hub.work_dir.join("data-root")).await?;
    std::os::unix::fs::symlink(&outside, &sessions_link)?;

    let s = hub
        .manager
        .create_session(create_params(ProviderKind::Mock, Some("沙箱")))
        .await?;
    let engine = Engine {
        store: Arc::clone(&hub.store),
        providers: Arc::new(mesh_providers::ProviderRegistry::new()),
        events: tokio::sync::broadcast::channel(16).0,
        publish_lock: Arc::new(tokio::sync::Mutex::new(())),
        shutting_down: Arc::new(AtomicBool::new(false)),
        auto_compact: Arc::new(tokio::sync::RwLock::new(BTreeMap::new())),
        claude_cache_ttl: Arc::new(tokio::sync::RwLock::new(Default::default())),
        delegated_models: Arc::new(tokio::sync::RwLock::new(None)),
        delegation_probe_cache: Arc::new(tokio::sync::RwLock::new(
            crate::sessions::engine::DelegationProbeCache::default(),
        )),
        browser_mcp_enabled: Arc::new(AtomicBool::new(false)),
        extra_mcps: Arc::new(tokio::sync::RwLock::new(None)),
        auto_approve_tool: Arc::new(tokio::sync::RwLock::new(None)),
        background: Default::default(),
        idle_exempt: Arc::new(tokio::sync::RwLock::new(None)),
        data_dir: hub.work_dir.join("data-root"),
    };
    assert!(matches!(
        engine.resolve_working_dir(&s).await,
        Err(SessionError::InvalidInput(_))
    ));
    hub.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn deferred_question_survives_failed_turn_and_restores_on_cold_reload() -> TestResult {
    let hub = TestHub::with_mock("deferred-survive").await?;
    let m = &hub.manager;
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("异步提问")))
        .await?;
    let req = QuestionRequest {
        id: "q-def-keep".into(),
        session_id: s.id.clone(),
        items: vec![QuestionItem {
            id: "i1".into(),
            prompt: "请选方案".into(),
            options: Vec::new(),
            multi_select: false,
            required: false,
            allow_text: true,
        }],
        deferred: true,
        awaiting_parent: false,
        created_at: 100,
    };
    hub.store
        .append_event(Some(&s.id), Event::QuestionRequested { request: req })
        .await?;

    let detail = m.get_session_detail(&s.id, None).await?;
    assert_eq!(detail.pending_questions.len(), 1);
    assert_eq!(detail.pending_questions[0].id, "q-def-keep");

    let live = m.live_for(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        assert_eq!(st.pending_questions.len(), 1);
        st.begin_test_turn("t-fail");
        let _ = st.finish_turn_state(false, true);
        assert_eq!(
            st.pending_questions.len(),
            1,
            "打断或失败回合不得静默清空 deferred 提问"
        );
    }
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn child_permission_cap_enforced_on_create_and_set_permission() -> TestResult {
    let hub = TestHub::with_mock("perm-cap").await?;
    let m = &hub.manager;
    let mut parent_params = create_params(ProviderKind::Mock, Some("Ask父"));
    parent_params.permission = Some(PermissionMode::Ask);
    let parent = m.create_session(parent_params).await?;

    let err = m
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            title: "越权子".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            permission: PermissionMode::Auto,
        })
        .await;
    assert!(matches!(err, Err(SessionError::InvalidInput(_))));

    let child = m
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            title: "合规子".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            permission: PermissionMode::Ask,
        })
        .await?;
    assert!(matches!(
        m.set_permission(&child.id, PermissionMode::Auto).await,
        Err(SessionError::InvalidInput(_))
    ));
    assert_eq!(
        m.get_session(&child.id).await?.permission,
        PermissionMode::Ask
    );
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn promote_idle_before_commit_failure_restores_original_fifo_order() -> TestResult {
    let hub = TestHub::with_mock("fifo-restore").await?;
    let m = &hub.manager;
    let s = m
        .create_session(create_params(ProviderKind::Mock, Some("FIFO")))
        .await?;
    let live = m.live_for(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.session.archived = false;
        st.session.status = SessionStatus::Idle;
        st.gate = QueueGate::Held;
        for id in ["q1", "q2", "q3"] {
            st.queue.push_back(QueuedMessage {
                id: id.into(),
                text: id.into(),
                images: Vec::new(),
                send_key: None,
            });
        }
    }
    m.shutdown_all().await;
    assert!(m.promote_queued_message(&s.id, "q3").await.is_err());
    let ids: Vec<String> = live
        .inner
        .lock()
        .await
        .queue
        .iter()
        .map(|item| item.id.clone())
        .collect();
    assert_eq!(ids, vec!["q1", "q2", "q3"]);
    Ok(())
}

#[tokio::test]
async fn parent_answering_one_deferred_question_preserves_escalated_sibling() -> TestResult {
    use crate::sessions::test_support::fake_driver::{FakeDriver, FakeDriverConfig};
    let drv = Arc::new(FakeDriver::from_config(FakeDriverConfig::new(
        ProviderKind::Mock,
    )));
    let hub = TestHub::with_drivers("deferred-iso", vec![drv]).await?;
    let m = &hub.manager;
    m.set_delegated_models(mock_delegation_map(&["fake-model"]))
        .await;
    let parent = m
        .create_session(create_params(ProviderKind::Mock, Some("父")))
        .await?;
    let child = m
        .create_child_session(CreateChildParams {
            id: Uuid::new_v4().to_string(),
            parent_id: parent.id.clone(),
            title: "子".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            permission: PermissionMode::Ask,
        })
        .await?;
    let live = m.live_for(&child.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.pending_questions.push(QuestionRequest {
            id: "q-parent".into(),
            session_id: child.id.clone(),
            items: Vec::new(),
            deferred: true,
            awaiting_parent: true,
            created_at: 1,
        });
        st.pending_questions.push(QuestionRequest {
            id: "q-human".into(),
            session_id: child.id.clone(),
            items: Vec::new(),
            deferred: true,
            awaiting_parent: false,
            created_at: 2,
        });
    }
    let mut rx = m.subscribe();
    m.respond_owned_child_question(&parent.id, &child.id, "q-parent", "answer-1")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(
            &e.event,
            Event::QuestionResolved {
                question_id,
                resolved_by: DecisionActor::ParentSession,
                ..
            } if question_id == "q-parent"
        )
    })
    .await?;
    let remaining = live.inner.lock().await.pending_questions.clone();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, "q-human");
    assert!(!remaining[0].awaiting_parent);
    m.shutdown_all().await;
    Ok(())
}
