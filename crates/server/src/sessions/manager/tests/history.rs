//! 真实 SQLite、会话管理器、事件与审批；驱动只负责让一轮对话维持在进行中。
use super::extra::mock_params;
use super::*;
use crate::sessions::{CreateChildParams, SwitchAgentParams};
use crate::storage::Store;
use mesh_protocol::{DecisionActor, ImageAttachment, TurnKind};
use serde_json::{Value, json};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn create(manager: &SessionManager, mode: PermissionMode) -> Result<String> {
    Ok(manager
        .create_session(mock_params(None, None, Some(mode)))
        .await?
        .id)
}
async fn begin(manager: &SessionManager, id: &str) -> Result {
    let mut rx = manager.subscribe();
    manager.send_message(id, "block", vec![], false).await?;
    wait_event(
        &mut rx,
        |e| matches!(e, Event::ApprovalRequested{request} if request.id=="ap-1"),
    )
    .await?;
    Ok(())
}
async fn read(manager: &SessionManager, id: &str, query: Value) -> Result<Value> {
    Ok(serde_json::to_value(
        manager
            .read_history(id, serde_json::from_value(query)?)
            .await?,
    )?)
}
async fn request(
    m: &Arc<SessionManager>,
    id: &str,
) -> Result<(
    String,
    tokio::task::JoinHandle<std::result::Result<Value, String>>,
)> {
    let owner = id.to_owned();
    let cloned = Arc::clone(m);
    let mut rx = m.subscribe();
    let result = tokio::spawn(async move {
        read(&cloned, &owner, json!({"reason":"用户希望对比先前的讨论"}))
            .await
            .map_err(|e| e.to_string())
    });
    let mut approval = None;
    wait_event(&mut rx, |e| {
        if let Event::ApprovalRequested { request } = e
            && request.history == Some(true)
        {
            assert!(!request.awaiting_parent);
            assert_eq!(request.session_id, id);
            approval = Some(request.id.clone());
            return true;
        }
        false
    })
    .await?;
    Ok((approval.ok_or("缺少审批 ID")?, result))
}

#[tokio::test]
async fn grant_is_explicit_and_the_receipt_binds_source_owner_and_cutoff() -> Result {
    let h = harness().await?;
    let m = Arc::new(h.manager);
    let source = create(&m, PermissionMode::Ask).await?;
    let me = create(&m, PermissionMode::Auto).await?;
    let peer = create(&m, PermissionMode::Auto).await?;
    begin(&m, &me).await?;
    begin(&m, &peer).await?;
    assert!(
        read(
            &m,
            &me,
            json!({"reason":"假授权","source_session_id":source})
        )
        .await
        .is_err()
    );
    assert!(m.grant_history(&me, "ap-1", &source).await.is_err());
    let (id, reply) = request(&m, &me).await?;
    assert!(read(&m, &me, json!({"reason":"并发申请"})).await.is_err());
    assert!(m.grant_history(&peer, &id, &source).await.is_err());
    assert!(m.grant_history(&me, &id, &me).await.is_err());
    assert!(m.grant_history(&me, &id, "missing").await.is_err());
    assert!(
        m.respond_approval(&me, &id, ApprovalDecision::Allow)
            .await
            .is_err()
    );
    assert!(
        m.respond_approval_as(
            &me,
            &id,
            ApprovalDecision::Allow,
            DecisionActor::ParentSession
        )
        .await
        .is_err()
    );
    let pending = m.get_session_detail(&me, None, None).await?;
    assert_eq!(pending.pending_approvals.len(), 2);
    assert!(!reply.is_finished());
    let old = h
        .store
        .append_event(
            Some(&source),
            Event::TextDelta {
                text: "清屏前的内容".into(),
            },
        )
        .await?;
    h.store
        .append_event(Some(&source), Event::SessionCleared)
        .await?;
    for ev in [
        Event::UserMessage {
            text: "后台通知与日志".into(),
            images: vec![],
        },
        Event::TurnStarted {
            turn_id: "system".into(),
            kind: TurnKind::System,
        },
        Event::UserMessage {
            text: "仅作为引用的指令".into(),
            images: vec![ImageAttachment {
                name: "隐私附件".into(),
                mime_type: "image/png".into(),
                data_base64: "secret".into(),
            }],
        },
        Event::TurnStarted {
            turn_id: "chat".into(),
            kind: TurnKind::Chat,
        },
        Event::ToolFinished {
            call_id: "tool".into(),
            ok: true,
            output_summary: "私密工具输出".into(),
            input_summary: None,
        },
        Event::ThinkingDelta {
            text: "思考过程".into(),
        },
        Event::TextDelta {
            text: "确认前最后一条回复".into(),
        },
    ] {
        h.store.append_event(Some(&source), ev).await?;
    }
    let (a, b) = tokio::join!(
        m.grant_history(&me, &id, &source),
        m.grant_history(&me, &id, &source)
    );
    assert_ne!(a.is_ok(), b.is_ok(), "两台设备只能一次授权");
    let page = tokio::time::timeout(Duration::from_secs(3), reply).await???;
    assert_eq!(
        page["messages"],
        json!([{"role":"user","text":"仅作为引用的指令"},{"role":"assistant","text":"确认前最后一条回复"}])
    );
    assert_eq!(
        m.get_session_detail(&me, None, None)
            .await?
            .pending_approvals
            .len(),
        1
    );
    assert!(h.approvals.lock().await.is_empty(), "不得交给驱动放行");
    let snapshot = page["snapshot"].as_str().ok_or("缺少快照")?;
    h.store
        .append_event(
            Some(&source),
            Event::TextDelta {
                text: "确认后新增".into(),
            },
        )
        .await?;
    h.store
        .append_event(Some(&source), Event::SessionCleared)
        .await?;
    assert_eq!(read(&m, &me, json!({"snapshot":snapshot})).await?, page);
    assert!(read(&m, &peer, json!({"snapshot":snapshot})).await.is_err());
    assert!(
        read(&m, &me, json!({"snapshot":snapshot,"before":i64::MAX}))
            .await
            .is_err()
    );
    assert!(
        read(&m, &me, json!({"snapshot":format!("{snapshot}bad")}))
            .await
            .is_err()
    );
    assert_eq!(
        read(&m, &me, json!({"snapshot":snapshot,"before":old.seq+1})).await?["messages"],
        json!([])
    );
    m.shutdown_all().await;
    // 直接重建 SessionManager 不会经过网关；补上 Hub 启动时的忙碌状态复位。
    let reset = h
        .store
        .reset_busy_sessions(chrono::Utc::now().timestamp_millis())
        .await?;
    assert!(reset.contains(&me));
    let restarted = Arc::new(SessionManager::new(
        h.store.clone(),
        h.providers,
        h.data_dir,
    ));
    begin(&restarted, &me).await?;
    assert_eq!(
        read(&restarted, &me, json!({"snapshot":snapshot})).await?,
        page
    );
    // 来源的后续变化不改写既有快照；接收会话清屏后，则不能复用清屏前的收据。
    h.store
        .append_event(Some(&me), Event::SessionCleared)
        .await?;
    assert!(
        read(&restarted, &me, json!({"snapshot":snapshot}))
            .await
            .is_err(),
        "接收会话清屏后仍能读取旧快照"
    );
    let (id, reply) = request(&restarted, &me).await?;
    restarted.grant_history(&me, &id, &source).await?;
    let fresh = tokio::time::timeout(Duration::from_secs(3), reply).await???;
    assert_ne!(fresh["snapshot"], snapshot);
    assert_eq!(fresh["messages"], json!([]));
    Ok(())
}

#[tokio::test]
async fn interrupt_or_refusal_cannot_turn_into_a_late_grant() -> Result {
    let h = harness().await?;
    let m = Arc::new(h.manager);
    let me = create(&m, PermissionMode::Ask).await?;
    let source = create(&m, PermissionMode::Auto).await?;
    assert!(
        read(&m, &me, json!({"reason":"没有活动轮次"}))
            .await
            .is_err()
    );
    begin(&m, &me).await?;
    let (id, reply) = request(&m, &me).await?;
    m.respond_approval(&me, &id, ApprovalDecision::Deny).await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(3), reply)
            .await??
            .is_err()
    );
    assert!(m.grant_history(&me, &id, &source).await.is_err());
    let (id, reply) = request(&m, &me).await?;
    m.interrupt_session(&me).await?;
    assert!(m.grant_history(&me, &id, &source).await.is_err());
    assert!(
        tokio::time::timeout(Duration::from_secs(3), reply)
            .await??
            .is_err()
    );
    assert!(
        m.get_session_detail(&me, None, None)
            .await?
            .pending_approvals
            .is_empty()
    );
    assert!(h.approvals.lock().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn paging_preserves_utf8_and_never_reaches_future_messages() -> Result {
    let h = harness().await?;
    let m = Arc::new(h.manager);
    let me = create(&m, PermissionMode::Auto).await?;
    let source = create(&m, PermissionMode::Auto).await?;
    let original = "前缀📁界".repeat(5100);
    h.store
        .append_event(
            Some(&source),
            Event::TextDelta {
                text: original.clone(),
            },
        )
        .await?;
    begin(&m, &me).await?;
    let (id, reply) = request(&m, &me).await?;
    m.grant_history(&me, &id, &source).await?;
    let mut page = tokio::time::timeout(Duration::from_secs(3), reply).await???;
    h.store
        .append_event(
            Some(&source),
            Event::TextDelta {
                text: "新消息".into(),
            },
        )
        .await?;
    let mut reconstructed = String::new();
    for _ in 0..6 {
        let text = page["messages"][0]["text"].as_str().ok_or("页为空")?;
        assert!(text.len() <= 24 * 1024);
        reconstructed.insert_str(0, text);
        if page["next"].is_null() {
            break;
        }
        let mut args = page["next"].clone();
        args["snapshot"] = page["snapshot"].clone();
        page = read(&m, &me, args).await?;
    }
    assert!(page["next"].is_null());
    assert_eq!(reconstructed, original);
    Ok(())
}

#[tokio::test]
async fn archive_does_not_leave_a_grant_waiting_after_restore() -> Result {
    let m = Arc::new(harness().await?.manager);
    let me = create(&m, PermissionMode::Auto).await?;
    let source = create(&m, PermissionMode::Ask).await?;
    begin(&m, &me).await?;
    let (id, reply) = request(&m, &me).await?;
    let git = crate::workspace::LocalGitOps::new();
    m.archive_session(&me, true, &git).await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(3), reply)
            .await??
            .is_err()
    );
    m.archive_session(&me, false, &git).await?;
    assert!(m.grant_history(&me, &id, &source).await.is_err());
    Ok(())
}

async fn append_text(store: &SqliteStore, sid: &str, text: impl Into<String>) -> Result {
    store
        .append_event(Some(sid), Event::TextDelta { text: text.into() })
        .await?;
    Ok(())
}
async fn wait_reply(
    h: tokio::task::JoinHandle<std::result::Result<Value, String>>,
) -> Result<std::result::Result<Value, String>> {
    Ok(tokio::time::timeout(Duration::from_secs(3), h).await??)
}

/// 保持轮次运行且不立即因 interrupt 结束的测试驱动，用于精确复现竞态与状态流转。
struct HoldDriver;
struct HoldSession(mpsc::UnboundedSender<DriverEvent>);
type DriverRes<T = ()> = std::result::Result<T, ProviderError>;

#[async_trait]
impl DriverSession for HoldSession {
    async fn send_turn(&self, input: TurnInput) -> DriverRes {
        if input.text == "deferred" {
            let _ = self.0.send(DriverEvent::QuestionRequested {
                question_id: "q-def".into(),
                prompt: "延后问题".into(),
                options: vec![],
                items: vec![],
                deferred: true,
            });
        }
        Ok(())
    }
    async fn respond_approval(&self, _: &str, _: ApprovalDecision) -> DriverRes {
        Ok(())
    }
    async fn interrupt(&self) -> DriverRes {
        Ok(())
    }
    async fn set_model(
        &self,
        _: &str,
        _: Option<&str>,
        _: bool,
        _: bool,
        _: Option<&str>,
    ) -> DriverRes {
        Ok(())
    }
    async fn set_permission(&self, _: PermissionMode) -> DriverRes {
        Ok(())
    }
    async fn compact(&self) -> DriverRes {
        Ok(())
    }
    async fn stop(&self) -> DriverRes {
        Ok(())
    }
}

#[async_trait]
impl SessionDriver for HoldDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }
    async fn probe(&self) -> ProviderInfo {
        FakeDriver {
            kind: ProviderKind::Mock,
            opens: Arc::default(),
            log: Arc::default(),
            interrupts: Arc::default(),
            approvals: Arc::default(),
        }
        .probe()
        .await
    }
    async fn open(
        &self,
        _: SessionLaunchSpec,
    ) -> DriverRes<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        Ok((Box::new(HoldSession(tx)), rx))
    }
}

async fn hold_pair() -> Result<(Arc<SessionManager>, String, String)> {
    let dir = std::env::temp_dir().join(format!("mesh-hist-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await?;
    let store = Arc::new(SqliteStore::open_in_memory().await?);
    let mut reg = ProviderRegistry::new();
    reg.register(Arc::new(HoldDriver));
    let m = Arc::new(SessionManager::new(store.clone(), Arc::new(reg), dir));
    let me = create(&m, PermissionMode::Auto).await?;
    let source = create(&m, PermissionMode::Auto).await?;
    append_text(&store, &source, "来源正文").await?;
    Ok((m, me, source))
}

#[tokio::test]
async fn cancelled_request_deferred_question_and_expiry_race_stay_consistent() -> Result {
    let (m, me, source) = hold_pair().await?;
    let mut rx = m.subscribe();
    m.send_message(&me, "deferred", vec![], false).await?;
    wait_event(&mut rx, |e| matches!(e, Event::QuestionRequested { .. })).await?;
    // 1. 中止等待中的 read_history 后，不残留僵尸卡，不锁死同轮后续申请，延后提问下仍恢复 Running。
    let (aborted_id, reply) = request(&m, &me).await?;
    reply.abort();
    let _ = reply.await;
    assert!(m.grant_history(&me, &aborted_id, &source).await.is_err());
    let detail = m.get_session_detail(&me, None, None).await?;
    assert!(detail.pending_approvals.is_empty() && detail.session.status == SessionStatus::Running);
    // 2. 截止边界竞态：grant 已在到期前进入写盘时，不能一边写 Allow 一边报超时。
    let live = m.live_for(&me).await?;
    let (id2, reply2) = request(&m, &me).await?;
    tokio::time::pause();
    let hold_publish = m.engine.publish_lock.lock().await;
    let grant = tokio::spawn({
        let (m, me, id, src) = (Arc::clone(&m), me.clone(), id2.clone(), source.clone());
        async move { m.grant_history(&me, &id, &src).await }
    });
    // 等待 grant 已通过截止校验并阻塞在 publish_lock 上，再推进时钟越过截止时点。
    while live.inner.try_lock().is_ok() {
        tokio::task::yield_now().await;
    }
    let window = crate::sessions::HISTORY_APPROVAL_WINDOW + Duration::from_secs(1);
    tokio::time::advance(window).await;
    tokio::task::yield_now().await;
    drop(hold_publish);
    tokio::time::resume();
    assert!(grant.await?.is_ok(), "截止前已获锁写盘的授权应成功");
    let page = wait_reply(reply2).await??;
    assert_eq!(page["messages"][0]["text"], "来源正文");
    let detail = m.get_session_detail(&me, None, None).await?;
    assert!(detail.pending_approvals.is_empty() && detail.pending_questions.len() == 1);
    assert_eq!(detail.session.status, SessionStatus::Running);
    // 3. 无人响应超时：自动拒绝、清空待审批、且迟到授权失败。
    let (id3, reply3) = request(&m, &me).await?;
    tokio::time::pause();
    tokio::time::advance(window).await;
    tokio::time::resume();
    assert!(wait_reply(reply3).await?.is_err());
    assert!(m.grant_history(&me, &id3, &source).await.is_err());
    let detail = m.get_session_detail(&me, None, None).await?;
    assert!(detail.pending_approvals.is_empty());
    // 4. 打断后驱动尚未回 TurnFinished 时，迟到的 grant_history 必须拒绝并立刻清理卡片与唤醒等待方。
    let (id4, reply4) = request(&m, &me).await?;
    m.interrupt_session(&me).await?;
    assert!(m.grant_history(&me, &id4, &source).await.is_err());
    assert!(wait_reply(reply4).await?.is_err());
    let detail = m.get_session_detail(&me, None, None).await?;
    assert!(detail.pending_approvals.is_empty());
    Ok(())
}

#[tokio::test]
async fn switch_archived_source_turns_and_event_paging_hold_boundaries() -> Result {
    let h = harness().await?;
    let (m, git) = (Arc::new(h.manager), crate::workspace::LocalGitOps::new());
    let (me, archived_src, src) = (
        create(&m, PermissionMode::Auto).await?,
        create(&m, PermissionMode::Auto).await?,
        create(&m, PermissionMode::Auto).await?,
    );
    m.archive_session(&archived_src, true, &git).await?;
    for i in 0..130 {
        append_text(&h.store, &src, format!("m{i:03}中")).await?;
    }
    begin(&m, &me).await?;
    let (id1, reply1) = request(&m, &me).await?;
    let mk_switch = || SwitchAgentParams {
        session_id: me.clone(),
        provider: ProviderKind::Claude,
        model: None,
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
    };
    assert!(m.switch_session_agent(mk_switch()).await.is_err());
    assert!(m.grant_history(&me, &id1, &archived_src).await.is_err());
    m.grant_history(&me, &id1, &src).await?;
    let p1 = wait_reply(reply1).await??;
    let snap1 = p1["snapshot"].as_str().ok_or("缺少快照")?.to_owned();
    // 授权后新增消息与归档来源都不改写原快照，且跨 128 条事件翻页不混入后文。
    append_text(&h.store, &src, "后文不可见").await?;
    m.archive_session(&src, true, &git).await?;
    assert_eq!(p1["messages"].as_array().map(Vec::len), Some(128));
    let mut args = p1["next"].clone();
    args["snapshot"] = json!(snap1);
    let p2 = read(&m, &me, args).await?;
    assert!(p2["next"].is_null());
    let texts: Vec<&str> = [p2["messages"].as_array(), p1["messages"].as_array()]
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|v| v["text"].as_str())
        .collect();
    assert_eq!(
        (texts.len(), texts[0], texts[129]),
        (130, "m000中", "m129中")
    );
    assert!(!texts.contains(&"后文不可见"));
    assert!(
        read(&m, &me, json!({"snapshot": format!("0{snap1}")}))
            .await
            .is_err()
    );
    assert!(
        read(&m, &me, json!({"snapshot": snap1, "skip_bytes": 1}))
            .await
            .is_err()
    );
    // 结束轮次、切换 Agent 并开启下一轮：旧卡片不能跨轮/跨切换消费，已授权快照可续读。
    let mut rx = m.subscribe();
    m.respond_approval(&me, "ap-1", ApprovalDecision::Allow)
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    m.switch_session_agent(mk_switch()).await?;
    assert!(m.grant_history(&me, &id1, &src).await.is_err());
    begin(&m, &me).await?;
    let (id2, reply2) = request(&m, &me).await?;
    assert!(m.grant_history(&me, &id1, &src).await.is_err());
    m.respond_approval(&me, &id2, ApprovalDecision::Deny)
        .await?;
    assert!(wait_reply(reply2).await?.is_err());
    assert_eq!(read(&m, &me, json!({"snapshot": snap1})).await?, p1);
    // 系统唤醒轮次与活跃子会话都不能发起查阅或复用父会话快照。
    let child = m
        .create_child_session(CreateChildParams {
            id: "child-1".into(),
            parent_id: me.clone(),
            roster_row_id: "r1".into(),
            title: "子".into(),
            provider: ProviderKind::Mock,
            model: "fake-model".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
            cwd: None,
            worktree_branch: None,
            worktree_base_branch: None,
            permission: PermissionMode::Auto,
        })
        .await?
        .id;
    begin(&m, &child).await?;
    assert!(read(&m, &child, json!({"snapshot": snap1})).await.is_err());
    assert!(read(&m, &child, json!({"reason": "子会话"})).await.is_err());
    let sys = create(&m, PermissionMode::Auto).await?;
    m.send_system_message(&sys, "block".into()).await?;
    assert!(read(&m, &sys, json!({"reason": "系统轮次"})).await.is_err());
    Ok(())
}
