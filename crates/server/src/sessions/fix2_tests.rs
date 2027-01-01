//! v0.8.50 第二轮 `sessions/` 缺陷修复确定性回归测试（零固定 sleep）。

use std::collections::BTreeMap;

use mesh_protocol::{
    ApprovalDecision, ContextResetKind, Event, ImageAttachment, PermissionMode, ProviderKind,
    QuestionItem, QuestionRequest, SessionStatus, TurnKind, TurnUsage,
};
use uuid::Uuid;

use crate::sessions::SessionError;
use crate::sessions::handoff::prepare_cross_agent_handoff;
use crate::sessions::queue_state::{MAX_MESSAGE_TEXT_BYTES, Next};
use crate::sessions::records::{CreateParams, validate_session_title};
use crate::sessions::telemetry::{
    ActiveTurn, context_boundary_with_limit, extend_session_stats, on_context,
};
use crate::sessions::test_support::{TestHub, TestResult};

fn mock_params(cwd: Option<String>) -> CreateParams {
    CreateParams {
        provider: ProviderKind::Mock,
        model: Some("fake-model".into()),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        cwd,
        title: None,
        permission: Some(PermissionMode::Auto),
    }
}

fn png_img(name: &str) -> ImageAttachment {
    ImageAttachment {
        name: name.into(),
        mime_type: "image/png".into(),
        // 合法 1x1 透明 PNG 的 Base64
        data_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".into(),
    }
}

#[tokio::test]
async fn validation_rejects_spoof_chars_cli_injection_and_checks_archived_first() -> TestResult {
    // V50-275: 标题拒绝控制字符（含 ANSI ESC）与 BiDi/零宽格式符
    for bad in ["a\x1b[31mred", "a\u{202e}exe", "a\u{200b}b", "a\0b"] {
        assert!(matches!(
            validate_session_title(bad),
            Err(SessionError::InvalidInput(_))
        ));
    }
    assert_eq!(validate_session_title("正常标题")?, "正常标题");

    let hub = TestHub::with_mock("fix2-validate").await?;
    let m = &hub.manager;
    let s = m.create_session(mock_params(hub.cwd())).await?;

    // V50-276 & V50-286: 附件名拦截 RLO/零宽，且 90 个中文字符（270B）按字符数允许
    assert!(matches!(
        m.send_message(&s.id, "hi", vec![png_img("a\u{202e}b.png")], false)
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.send_message(&s.id, "hi", vec![png_img("a\u{200b}b.png")], false)
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    let cjk_name = format!("{}.png", "图".repeat(90));
    assert!(cjk_name.len() > 255 && cjk_name.chars().count() <= 255);
    m.send_message(&s.id, "cjk-img", vec![png_img(&cjk_name)], false)
        .await?;

    // V50-680: set_model 拒绝 CLI 选项注入（即使含换行或 '-' 前缀）
    assert!(matches!(
        m.set_model(
            &s.id,
            "--dangerously-skip-permissions\n--evil",
            None,
            None,
            None,
            None
        )
        .await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.set_model(&s.id, "fake-model", Some("--evil".into()), None, None, None)
            .await,
        Err(SessionError::InvalidInput(_))
    ));

    // V50-620: 已归档会话空参数先返回 Archived 而非 InvalidInput
    m.archive_session(&s.id, true).await?;
    assert!(matches!(
        m.set_model(&s.id, "", None, None, None, None).await,
        Err(SessionError::Archived)
    ));
    assert!(matches!(
        m.respond_question(&s.id, "q1", "").await,
        Err(SessionError::Archived)
    ));
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn switch_guards_system_queue_and_set_model_clears_context_used() -> TestResult {
    let hub = TestHub::with_mock("fix2-switch").await?;
    let m = &hub.manager;
    let s = m.create_session(mock_params(hub.cwd())).await?;
    let live = m.live_for(&s.id).await?;

    // V50-686: 同厂商切模型清空 context_used 与 context_limit
    {
        let mut st = live.inner.lock().await;
        st.session.context_used = Some(400_000);
        st.session.context_limit = 500_000;
    }
    let updated = m
        .set_model(&s.id, "other-model", None, None, None, None)
        .await?;
    assert_eq!(updated.context_used, None);
    assert_eq!(updated.context_limit, 0);

    // V50-688: system_queue 非空时 switch_session_agent 必须返回 Busy
    live.inner
        .lock()
        .await
        .system_queue
        .push_back("wake".into());
    assert!(matches!(
        m.switch_session_agent(crate::sessions::SwitchAgentParams {
            session_id: s.id.clone(),
            provider: ProviderKind::Claude,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
        })
        .await,
        Err(SessionError::Busy)
    ));
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn queue_update_and_decisions_enforce_byte_quotas_and_error_stops_system_queue() -> TestResult
{
    let hub = TestHub::with_mock("fix2-quota").await?;
    let m = &hub.manager;
    let s = m.create_session(mock_params(hub.cwd())).await?;
    let live = m.live_for(&s.id).await?;

    // V50-356 / S2-110 #1: update_queued_message 强制校验 MAX_QUEUE_TOTAL_BYTES
    let big = "a".repeat(MAX_MESSAGE_TEXT_BYTES - 16);
    {
        let mut st = live.inner.lock().await;
        st.session.status = SessionStatus::Running;
        st.queue.push_back(mesh_protocol::QueuedMessage {
            id: "q1".into(),
            text: big.clone(),
            images: vec![],
            queued_at: 1,
        });
        st.queue.push_back(mesh_protocol::QueuedMessage {
            id: "q2".into(),
            text: big.clone(),
            images: vec![],
            queued_at: 2,
        });
        for i in 4..=9 {
            st.queue.push_back(mesh_protocol::QueuedMessage {
                id: format!("q{i}"),
                text: big.clone(),
                images: vec![],
                queued_at: i,
            });
        }
        st.queue.push_back(mesh_protocol::QueuedMessage {
            id: "q3".into(),
            text: "x".into(),
            images: vec![],
            queued_at: 3,
        });
    }
    assert!(matches!(
        m.update_queued_message(&s.id, "q3", &big).await,
        Err(SessionError::InvalidInput(_))
    ));

    // S2-110 #2/#5: 拒绝理由与提问回答强制校验单条长度上限
    let too_long = "b".repeat(MAX_MESSAGE_TEXT_BYTES + 1);
    assert!(matches!(
        m.respond_approval(&s.id, "ap1", ApprovalDecision::Deny, Some(too_long.clone()))
            .await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(matches!(
        m.respond_question(&s.id, "q1", &too_long).await,
        Err(SessionError::InvalidInput(_))
    ));

    // V50-358: Error 态下 take_next 不再自动消费 system_queue
    {
        let mut st = live.inner.lock().await;
        st.queue.clear();
        st.system_queue.push_back("sys".into());
        st.session.status = SessionStatus::Error;
        assert!(!st.has_pending_work());
        assert!(matches!(st.take_next(), Next::Idle));
    }
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn archive_resolves_deferred_clears_inflight_and_cascades_grandchildren() -> TestResult {
    let hub = TestHub::with_mock("fix2-archive").await?;
    let m = &hub.manager;
    let parent = m.create_session(mock_params(hub.cwd())).await?;
    let mut rx = m.subscribe();

    // V50-054 / S2-109 #2/#5: 归档落盘 QuestionResolved，恢复后不复活 deferred 提问
    let q = QuestionRequest {
        id: "q-def-1".into(),
        session_id: parent.id.clone(),
        items: vec![QuestionItem {
            id: "i1".into(),
            prompt: "选一个".into(),
            options: vec![mesh_protocol::QuestionOption {
                id: "a".into(),
                label: "A".into(),
            }],
            multi_select: false,
        }],
        deferred: true,
        awaiting_parent: false,
        created_at: 100,
    };
    let live = m.live_for(&parent.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.pending_questions.push(q.clone());
        st.in_flight_deferred_answers
            .insert("q-def-1".into(), "queued-1".into());
    }
    hub.store
        .append_event(Some(&parent.id), Event::QuestionRequested { request: q })
        .await?;

    // S2-109 #13: 人造孙会话（深度=2），验证归档递归级联
    let mut child = mock_session_with_parent("child-1", Some(parent.id.clone()));
    let mut grand = mock_session_with_parent("grand-1", Some(child.id.clone()));
    child.cwd = hub.cwd();
    grand.cwd = hub.cwd();
    hub.store.save_session(&child).await?;
    hub.store.save_session(&grand).await?;

    m.archive_session(&parent.id, true).await?;
    assert!(m.get_session(&child.id).await?.archived);
    assert!(m.get_session(&grand.id).await?.archived);
    // V50-055 / S2-109 #3: 归档清理 in_flight_deferred_answers
    assert!(
        live.inner
            .lock()
            .await
            .in_flight_deferred_answers
            .is_empty()
    );

    let mut saw_resolved = false;
    while let Ok(env) = rx.try_recv() {
        if env.session_id.as_deref() == Some(parent.id.as_str())
            && matches!(&env.event, Event::QuestionResolved { question_id, .. } if question_id == "q-def-1")
        {
            saw_resolved = true;
        }
    }
    assert!(saw_resolved, "归档必须发射 QuestionResolved");

    m.archive_session(&parent.id, false).await?;
    let detail = m.get_session_detail(&parent.id, None).await?;
    assert!(
        detail.pending_questions.is_empty(),
        "取消归档不得复活已关闭的 deferred 提问"
    );
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn list_pending_and_collab_pending_discover_cold_deferred_questions() -> TestResult {
    let hub = TestHub::with_mock("fix2-cold-pending").await?;
    let m = &hub.manager;
    let parent = m.create_session(mock_params(hub.cwd())).await?;
    let mut child = mock_session_with_parent("cold-child", Some(parent.id.clone()));
    child.cwd = hub.cwd();
    hub.store.save_session(&child).await?;

    // 直接落盘未加载到 lives 的冷会话 deferred 提问（模拟 Hub 重启后）
    hub.store
        .append_event(
            Some(&parent.id),
            Event::QuestionRequested {
                request: QuestionRequest {
                    id: "q-cold-human".into(),
                    session_id: parent.id.clone(),
                    items: vec![],
                    deferred: true,
                    awaiting_parent: false,
                    created_at: 1,
                },
            },
        )
        .await?;
    hub.store
        .append_event(
            Some(&child.id),
            Event::QuestionRequested {
                request: QuestionRequest {
                    id: "q-cold-parent".into(),
                    session_id: child.id.clone(),
                    items: vec![],
                    deferred: true,
                    awaiting_parent: true,
                    created_at: 2,
                },
            },
        )
        .await?;
    m.lives.lock().await.clear();

    // V50-171
    let (_, qs) = m.list_pending().await;
    assert!(qs.iter().any(|q| q.id == "q-cold-human"));
    // V50-941
    let cqs = m.list_collab_pending_questions(Some(&parent.id)).await;
    assert!(cqs.iter().any(|q| q.request_id == "q-cold-parent"));
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn telemetry_guards_auto_compact_manual_spike_clamp_and_contradictory_usage() -> TestResult {
    let hub = TestHub::with_mock("fix2-telemetry").await?;
    let m = &hub.manager;
    let s = m.create_session(mock_params(hub.cwd())).await?;
    let live = m.live_for(&s.id).await?;

    // V50-682: 普通 Chat 回合收到 Compact 后屏蔽迟到高水位回弹
    {
        let mut st = live.inner.lock().await;
        st.session.status = SessionStatus::Running;
        st.session.context_used = Some(450_000);
        st.session.context_limit = 500_000;
        st.current_turn = Some(ActiveTurn::new(
            "chat-1".into(),
            TurnKind::Chat,
            &st.session,
            false,
            false,
        ));
    }
    on_context(
        &m.engine,
        &live,
        None,
        Some(500_000),
        Some(ContextResetKind::Compact),
    )
    .await?;
    on_context(&m.engine, &live, Some(460_000), Some(500_000), None).await?;
    assert_eq!(live.inner.lock().await.session.context_used, None);

    // V50-683: 手动 compact 初始 context_used=None 时，摘要膨胀值不固化
    {
        let mut st = live.inner.lock().await;
        st.session.context_used = None;
        st.current_turn = Some(ActiveTurn::new(
            "cmp-1".into(),
            TurnKind::Compact,
            &st.session,
            false,
            false,
        ));
    }
    on_context(&m.engine, &live, Some(520_000), Some(1_000_000), None).await?;
    on_context(
        &m.engine,
        &live,
        None,
        Some(1_000_000),
        Some(ContextResetKind::Compact),
    )
    .await?;
    assert_eq!(live.inner.lock().await.session.context_used, None);

    // S2-109 #11: u64::MAX 不导致 SQLite 编码错误误杀驱动
    live.inner.lock().await.current_turn = None;
    on_context(&m.engine, &live, Some(u64::MAX), Some(1_000_000), None).await?;
    assert_eq!(
        live.inner.lock().await.session.context_used,
        Some(i64::MAX as u64)
    );

    // S2-109 #10: fallback boundary 保留已知 limit
    assert!(matches!(
        context_boundary_with_limit(ContextResetKind::Compact, 200_000),
        Event::ContextUpdated {
            limit: 200_000,
            reset: Some(ContextResetKind::Compact),
            ..
        }
    ));

    // V50-692 & S2-109 #12: 统计校正矛盾 total_tokens，且超 200 采样保留峰值与 Compact 边界
    let mut events = vec![mesh_protocol::EventEnvelope {
        seq: 1,
        ts: 1,
        session_id: Some(s.id.clone()),
        event: Event::TurnFinished {
            turn_id: "t1".into(),
            ok: true,
            interrupted: false,
            error: None,
            duration_ms: 1,
            wait_ms: 0,
            model: None,
            provider: None,
            usage: Some(TurnUsage {
                input_tokens: 120_000,
                output_tokens: 5_000,
                total_tokens: 100,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                inferences: None,
            }),
            suppress_notify: false,
            git_base_sha: None,
            git_head_sha: None,
        },
    }];
    for seq in 2..=260u64 {
        let used = if seq == 10 {
            520_000
        } else if seq == 11 {
            28_000
        } else {
            seq * 100
        };
        events.push(mesh_protocol::EventEnvelope {
            seq,
            ts: seq as i64,
            session_id: Some(s.id.clone()),
            event: Event::ContextUpdated {
                used,
                limit: 1_000_000,
                measured: Some(true),
                reset: (seq == 11).then_some(ContextResetKind::Compact),
            },
        });
    }
    let mut stats = mesh_protocol::SessionStats::default();
    extend_session_stats(&mut stats, &events);
    assert_eq!(stats.total_usage.total_tokens, 125_000);
    assert!(stats.context_history.iter().any(|p| p.used == 520_000));
    assert!(
        stats
            .context_history
            .iter()
            .any(|p| p.used == 28_000 && p.reset == Some(ContextResetKind::Compact))
    );
    m.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn handoff_scans_past_16_context_updates_and_512_small_deltas() -> TestResult {
    let hub = TestHub::with_mock("fix2-handoff").await?;
    let s = hub.manager.create_session(mock_params(hub.cwd())).await?;
    hub.store
        .append_event(
            Some(&s.id),
            Event::UserMessage {
                text: "KEY-EARLY-REQUIREMENT".into(),
                images: vec![],
            },
        )
        .await?;
    for _ in 0..520 {
        hub.store
            .append_event(Some(&s.id), Event::TextDelta { text: "ab".into() })
            .await?;
    }
    hub.store
        .append_event(
            Some(&s.id),
            Event::ContextUpdated {
                used: 0,
                limit: 0,
                measured: Some(false),
                reset: Some(ContextResetKind::Switch),
            },
        )
        .await?;
    for i in 0..20u64 {
        hub.store
            .append_event(
                Some(&s.id),
                Event::ContextUpdated {
                    used: 100 + i,
                    limit: 10_000,
                    measured: Some(true),
                    reset: None,
                },
            )
            .await?;
    }
    let before_seq = hub.store.latest_seq().await? + 1;
    let (section, _) = prepare_cross_agent_handoff(
        &hub.manager.engine,
        &s.id,
        ProviderKind::Mock,
        before_seq,
        true,
        None,
        None,
    )
    .await;
    let text = section.ok_or("应生成重置交接摘要")?;
    assert!(text.contains("KEY-EARLY-REQUIREMENT"), "{text}");
    hub.manager.shutdown_all().await;
    Ok(())
}

fn mock_session_with_parent(id: &str, parent_id: Option<String>) -> mesh_protocol::Session {
    mesh_protocol::Session {
        id: format!("{id}-{}", Uuid::new_v4()),
        title: id.into(),
        provider: ProviderKind::Mock,
        model: "fake-model".into(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: BTreeMap::new(),
        cwd: None,
        permission: PermissionMode::Auto,
        status: SessionStatus::Idle,
        external_id: None,
        parent_id,
        archived: false,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: false,
        pending_summary: None,
        created_at: 1,
        updated_at: 1,
        last_user_message_at: 1,
    }
}
