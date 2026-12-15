//! 会话管理器单元测试：夹具、基础对话轮次、自动取标题与排队插话。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, Event, EventEnvelope, PermissionMode, ProviderKind, SessionStatus,
};
use mesh_providers::ProviderRegistry;
use tokio::sync::Mutex;

use crate::sessions::SessionManager;
use crate::sessions::records::CreateParams;
use crate::storage::SqliteStore;

mod fake_driver;

use fake_driver::{FakeDriver, LaunchLog};

struct Harness {
    manager: SessionManager,
    store: Arc<SqliteStore>,
    providers: Arc<ProviderRegistry>,
    opens: LaunchLog,
    log: Arc<Mutex<Vec<String>>>,
    interrupts: Arc<AtomicUsize>,
    approvals: Arc<Mutex<Vec<(String, ApprovalDecision)>>>,
    data_dir: std::path::PathBuf,
    dir: std::path::PathBuf,
}

async fn harness() -> Result<Harness, String> {
    let root = std::env::temp_dir().join(format!("mesh-ses-{}", uuid::Uuid::new_v4()));
    let data_dir = root.join("data");
    let work_dir = root.join("work");
    tokio::fs::create_dir_all(&data_dir)
        .await
        .map_err(|err| err.to_string())?;
    tokio::fs::create_dir_all(&work_dir)
        .await
        .map_err(|err| err.to_string())?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let interrupts = Arc::new(AtomicUsize::new(0));
    let approvals = Arc::new(Mutex::new(Vec::new()));
    let opens = Arc::new(Mutex::new(Vec::new()));
    let store = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|err| err.to_string())?,
    );
    let mut registry = ProviderRegistry::new();
    for kind in [ProviderKind::Mock, ProviderKind::Claude] {
        registry.register(Arc::new(FakeDriver {
            opens: Arc::clone(&opens),
            log: Arc::clone(&log),
            interrupts: Arc::clone(&interrupts),
            approvals: Arc::clone(&approvals),
            ..FakeDriver::new(kind)
        }));
    }
    let providers = Arc::new(registry);
    Ok(Harness {
        manager: SessionManager::new(store.clone(), providers.clone(), data_dir.clone()),
        store,
        providers,
        opens,
        log,
        interrupts,
        approvals,
        data_dir,
        dir: work_dir,
    })
}

async fn wait_event(
    rx: &mut tokio::sync::broadcast::Receiver<EventEnvelope>,
    mut pred: impl FnMut(&Event) -> bool,
) -> Result<(), String> {
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match rx.recv().await {
                Ok(envelope) if pred(&envelope.event) => return Ok(()),
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(err) => return Err(err.to_string()),
            }
        }
    })
    .await;
    match result {
        Ok(inner) => inner,
        Err(_) => Err("等待事件超时".into()),
    }
}

#[tokio::test]
async fn creates_session_and_runs_turn() -> Result<(), String> {
    let Harness {
        manager,
        data_dir,
        dir,
        ..
    } = harness().await?;
    assert!(
        manager
            .create_session(CreateParams {
                provider: ProviderKind::Mock,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: Some("/missing".into()),
                title: None,
                permission: None,
            })
            .await
            .is_err()
    );
    assert!(
        manager
            .create_session(CreateParams {
                provider: ProviderKind::Codex,
                model: None,
                effort: None,
                fast: false,
                thinking: false,
                context_tier: None,
                cwd: Some(dir.to_string_lossy().into()),
                title: None,
                permission: None,
            })
            .await
            .is_err()
    );
    let mut rx = manager.subscribe();
    // 不传 cwd 时属于无项目会话，后台自动分配沙箱目录。
    let no_proj = manager
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            title: Some("无项目".into()),
            permission: None,
        })
        .await
        .map_err(|err| err.to_string())?;
    assert!(no_proj.cwd.is_none());
    let (queued, queue_id) = manager
        .send_message(&no_proj.id, "hello", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(!queued);
    assert!(queue_id.is_none());
    wait_event(&mut rx, |event| {
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert!(
        data_dir
            .join("sessions")
            .join(&no_proj.id)
            .join("workspace")
            .is_dir()
    );

    let detail = manager
        .get_session_detail(&no_proj.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert_eq!(detail.session.external_id.as_deref(), Some("ext-1"));
    assert_eq!(detail.session.effort.as_deref(), Some("medium"));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn untitled_session_takes_first_message_as_title() -> Result<(), String> {
    let Harness { manager, dir, .. } = harness().await?;
    let cwd = Some(dir.to_string_lossy().into_owned());
    let mut rx = manager.subscribe();
    let untitled = manager
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: cwd.clone(),
            title: None,
            permission: None,
        })
        .await
        .map_err(|err| err.to_string())?;
    assert!(untitled.title.is_empty());
    manager
        .send_message(
            &untitled.id,
            "  帮我检查\n一下全量测试的失败用例并逐个修复  ",
            Vec::new(),
            false,
        )
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| matches!(event, Event::TurnFinished { .. })).await?;
    let renamed = manager
        .get_session(&untitled.id)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(renamed.title, "帮我检查 一下全量测试的失败用例并逐");

    let named = manager
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: None,
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd,
            title: Some("自定义".into()),
            permission: None,
        })
        .await
        .map_err(|err| err.to_string())?;
    manager
        .send_message(&named.id, "hello", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| matches!(event, Event::TurnFinished { .. })).await?;
    let kept = manager
        .get_session(&named.id)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(kept.title, "自定义");
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn queues_steers_and_cancels() -> Result<(), String> {
    let Harness {
        manager,
        log,
        interrupts,
        dir,
        ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(CreateParams {
            provider: ProviderKind::Mock,
            model: Some("fake-model".into()),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: Some(dir.to_string_lossy().into_owned()),
            title: None,
            permission: Some(PermissionMode::Ask),
        })
        .await
        .map_err(|err| err.to_string())?;
    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        matches!(event, Event::ApprovalRequested { .. })
    })
    .await?;
    let (queued, drop_id) = manager
        .send_message(&session.id, "drop", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    let drop_id = drop_id.ok_or("缺少队列 ID")?;
    let removed = manager
        .cancel_queued_message(&session.id, &drop_id)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(removed.id, drop_id);
    assert_eq!(removed.text, "drop");
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(detail.queue.is_empty());
    assert_eq!(detail.session.status, SessionStatus::WaitingApproval);
    let (queued, _) = manager
        .send_message(&session.id, "later", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    let (queued, _) = manager
        .send_message(&session.id, "now", Vec::new(), true)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    let queued = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?
        .queue;
    assert_eq!(
        queued.iter().map(|q| q.text.as_str()).collect::<Vec<_>>(),
        ["later", "now"]
    );
    assert_eq!(interrupts.load(Ordering::SeqCst), 0);
    manager
        .respond_approval(&session.id, "ap-1", ApprovalDecision::Allow)
        .await
        .map_err(|err| err.to_string())?;
    let mut finished = 0;
    wait_event(&mut rx, |event| {
        if matches!(event, Event::TurnFinished { ok: true, .. }) {
            finished += 1;
        }
        finished == 3
    })
    .await?;
    assert_eq!(interrupts.load(Ordering::SeqCst), 0);
    assert_eq!(
        log.lock().await.clone(),
        vec!["block".to_owned(), "later".to_owned(), "now".to_owned()]
    );
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(detail.queue.is_empty());
    assert_eq!(detail.session.status, SessionStatus::Idle);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

mod agent_switch;
mod controls;
mod extra;
mod launch;
mod queue;
mod unread;

#[tokio::test]
async fn pending_reads_only_live_actionable_requests() -> Result<(), Box<dyn std::error::Error>> {
    let h = harness().await?;
    for archived in [false, true] {
        let session = h
            .manager
            .create_session(extra::mock_params(None, None, None))
            .await?;
        let live = h.manager.live_for(&session.id).await?;
        let mut state = live.inner.lock().await;
        state.session.archived = archived;
        state.pending.push(mesh_protocol::ApprovalRequest {
            id: "a".into(),
            session_id: session.id.clone(),
            tool_name: "工具".into(),
            summary: "请求".into(),
            detail: None,
            created_at: 1,
        });
        for awaiting_parent in [false, true] {
            state
                .pending_questions
                .push(mesh_protocol::QuestionRequest {
                    id: "q".into(),
                    session_id: session.id.clone(),
                    items: Vec::new(),
                    deferred: true,
                    awaiting_parent,
                    created_at: 2,
                });
        }
    }
    let (approvals, questions) = h.manager.list_pending().await;
    assert_eq!((approvals.len(), questions.len()), (1, 1));
    assert!(questions[0].deferred && !questions[0].awaiting_parent);
    assert_eq!(approvals[0].session_id, questions[0].session_id);
    assert_eq!(h.manager.list_pending().await, (approvals, questions));
    Ok(())
}

#[tokio::test]
async fn small_history_pages_do_not_expose_overscanned_turns()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::Store;
    let h = harness().await?;
    let session = h
        .manager
        .create_session(extra::mock_params(None, None, None))
        .await?;
    let message = |text: &str| Event::UserMessage {
        text: text.into(),
        images: vec![],
    };
    let delta = || Event::TextDelta {
        text: "增量".into(),
    };
    let mut events = vec![
        message("第一轮"),
        delta(),
        message("第二轮"),
        delta(),
        delta(),
    ];
    events.push(message("长回合"));
    events.extend((0..132).map(|_| delta()));
    let persisted = h.store.save_session_events(&session, events).await?;
    let page = h
        .manager
        .get_session_detail(&session.id, None, Some(1))
        .await?;
    assert_eq!(page.events, &persisted[5..]);
    assert!(page.has_more);
    let previous = h
        .manager
        .get_session_detail(&session.id, Some(persisted[5].seq), Some(1))
        .await?;
    assert_eq!(previous.events, &persisted[2..5]);
    assert!(previous.has_more);
    Ok(())
}

#[tokio::test]
async fn stats_cache_uses_only_missing_ranges_and_never_counts_overlap_twice()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::Store;
    use mesh_protocol::{ContextResetKind, StreamChannel, TurnUsage};
    let h = harness().await?;
    let session = h
        .manager
        .create_session(extra::mock_params(None, None, None))
        .await?;
    let done = |id: &str| Event::TurnFinished {
        turn_id: id.into(),
        ok: true,
        interrupted: false,
        error: None,
        duration_ms: 1,
        wait_ms: 0,
        model: None,
        provider: None,
        usage: Some(TurnUsage {
            total_tokens: 7,
            ..Default::default()
        }),
    };
    let user = || Event::UserMessage {
        text: "开始".into(),
        images: vec![],
    };
    let mut all = h
        .store
        .save_session_events(&session, vec![user(), done("t1"), user(), done("t2")])
        .await?;
    let load = || h.manager.get_session_detail(&session.id, None, Some(1));
    let (first, second) = tokio::join!(load(), load());
    let first = first?.stats.ok_or("缺少统计")?;
    assert_eq!(first.turn_count, 2);
    assert_eq!(second?.stats.as_ref(), Some(&first));
    let reads = || h.manager.stats.gap_reads.load(Ordering::Relaxed);
    assert_eq!(reads(), 1);
    let appended = h
        .store
        .save_session_events(
            &session,
            vec![
                Event::ContextUpdated {
                    used: 120,
                    limit: 1000,
                    measured: Some(true),
                    reset: None,
                },
                Event::StreamRollback {
                    channel: StreamChannel::Text,
                    chars: 1,
                },
                Event::ContextUpdated {
                    used: 15,
                    limit: 1000,
                    measured: Some(true),
                    reset: Some(ContextResetKind::Compact),
                },
                done("t3"),
            ],
        )
        .await?;
    all.extend(appended);
    let extended = load().await?.stats.ok_or("缺少增量统计")?;
    assert_eq!(reads(), 1, "页内增量不能再读遥测表");
    assert_eq!(extended.context_compactions, Some(1));
    assert_eq!(extended.context_peak, Some(120));
    assert_eq!(extended.total_usage.total_tokens, 21);
    all.extend(
        h.store
            .save_session_events(&session, vec![user(), done("t4"), user(), done("t5")])
            .await?,
    );
    let last = load().await?.stats.ok_or("缺少跨页统计")?;
    assert_eq!(reads(), 2);
    let mut rebuilt = mesh_protocol::SessionStats::default();
    crate::sessions::telemetry::extend_session_stats(&mut rebuilt, &all);
    assert_eq!(last, rebuilt);
    assert_eq!(last.turn_count, 5);
    assert_eq!(last.total_usage.total_tokens, 35);
    let _ = h
        .manager
        .get_session_history(&session.id, last.as_of_seq, Some(1))
        .await?;
    assert_eq!(reads(), 2, "向前翻页不能重算统计");
    Ok(())
}
