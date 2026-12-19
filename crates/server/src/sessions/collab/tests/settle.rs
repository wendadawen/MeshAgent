//! 用协作脚本驱动精确复现不同终态，核对队列顺序与入库边界。

use mesh_protocol::{ErrorCode, SessionStatus, TurnKind};

use super::*;
use crate::sessions::collab::CollabDispatch;
use crate::sessions::turn::{LaunchMode, TurnSpec, launch_turn_as};

async fn block(h: &CollabHarness, sid: &str) -> TestResult<broadcast::Receiver<EventEnvelope>> {
    let mut rx = h.manager.subscribe();
    h.manager
        .send_message(sid, "[BLOCK]", Vec::new(), false)
        .await?;
    wait_event(&mut rx, |env| {
        matches!(&env.event, Event::ApprovalRequested { .. })
    })
    .await?;
    Ok(rx)
}

async fn queue(h: &CollabHarness, sid: &str, text: &str) -> TestResult<String> {
    let (_, id) = h.manager.send_message(sid, text, Vec::new(), false).await?;
    Ok(id.ok_or("消息未入队")?)
}

#[tokio::test]
async fn committed_promotion_failure_is_not_replayed_and_drains_both_queues() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    queue(&h, &sid, "普通排队").await?;
    let id = queue(&h, &sid, "[LAUNCH_ERR]").await?;
    assert!(
        h.manager
            .send_system_message(&sid, "系统提醒".into())
            .await?
    );
    h.manager.promote_queued_message(&sid, &id).await?;
    for (expected_ok, expected_stop) in
        [(false, true), (false, false), (true, false), (true, false)]
    {
        let env = wait_turn_finished(&mut rx, &sid, None).await?;
        assert!(
            matches!(env.event, Event::TurnFinished {ok, interrupted, ..} if (ok, interrupted) == (expected_ok, expected_stop))
        );
    }
    assert_eq!(
        *h.sent.lock().await,
        ["[BLOCK]", "[LAUNCH_ERR]", "普通排队", "系统提醒"]
    );
    let page = h.manager.get_session_detail(&sid, None, None).await?;
    assert!(page.queue.is_empty());
    assert_eq!(page.events.iter().filter(|env| matches!(&env.event, Event::UserMessage { text, .. } if text == "[LAUNCH_ERR]")).count(), 1);
    Ok(())
}

#[tokio::test]
async fn cold_promotion_open_failure_commits_message_and_reports_failed_turn() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    let id = queue(&h, &sid, "冷启动提升").await?;
    h.manager.interrupt_session(&sid).await?;
    wait_turn_finished(&mut rx, &sid, None).await?;
    h.manager.sleep_session(&sid).await?;
    h.fail_open.store(true, Ordering::SeqCst);
    // 空闲提升走异步冷启动：不在 action 锁内等待拉起，立即返回；拉起失败以失败轮次呈现而非丢消息。
    h.manager.promote_queued_message(&sid, &id).await?;
    let failed = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(matches!(
        failed.event,
        Event::TurnFinished {
            ok: false,
            interrupted: false,
            ..
        }
    ));
    let after = h.manager.get_session_detail(&sid, None, None).await?;
    assert!(after.queue.is_empty());
    assert_eq!(*h.sent.lock().await, ["[BLOCK]"]);
    assert_eq!(
        after
            .events
            .iter()
            .filter(
                |env| matches!(&env.event, Event::UserMessage { text, .. } if text == "冷启动提升")
            )
            .count(),
        1
    );
    assert_eq!(
        h.manager.get_session(&sid).await?.status,
        SessionStatus::Error
    );
    Ok(())
}

#[tokio::test]
async fn driver_exit_reopens_driver_and_runs_user_then_system() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    queue(&h, &sid, "[CRASH]").await?;
    queue(&h, &sid, "崩溃后继续").await?;
    assert!(
        h.manager
            .send_system_message(&sid, "系统提醒".into())
            .await?
    );
    h.manager
        .respond_approval(&sid, "ap-1", ApprovalDecision::Allow)
        .await?;
    wait_turn_finished(&mut rx, &sid, None).await?;
    let crash = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(
        matches!(crash.event, Event::TurnFinished { error: Some(err), .. } if err.code == ErrorCode::AgentExited)
    );
    for _ in 0..2 {
        let env = wait_turn_finished(&mut rx, &sid, None).await?;
        assert!(matches!(env.event, Event::TurnFinished { ok: true, .. }));
    }
    let sent = h.sent.lock().await;
    assert_eq!(sent.len(), 4);
    // 崩溃恢复会为用户请求补入上一轮断流上下文。
    assert!(sent[2].ends_with("崩溃后继续"));
    assert_eq!(sent[3], "系统提醒");
    Ok(())
}

#[tokio::test]
async fn rejected_collab_upsert_finishes_reserved_turn_and_runs_pending_system_work() -> TestResult
{
    let h = setup().await?;
    let (_, child) = create_parent_and_child(&h, "子会话").await?;
    let m = &h.manager;
    let mut rx = m.subscribe();
    let live = m.live_for(&child).await?;
    let tid = Uuid::new_v4();
    {
        let _action = live.action.lock().await;
        live.ensure_driver(&m.engine).await?;
        live.inner
            .lock()
            .await
            .system_queue
            .push_back("系统提醒".into());
        // 模拟派发预检之后归属失效，由真实 SQLite 的协作写入校验拒绝。
        let dispatch = CollabDispatch {
            parent_id: "不存在的父会话".into(),
            turn_id: tid,
            round: 1,
        };
        let spec = TurnSpec::collab(TurnKind::Chat, "未投递", dispatch);
        assert!(
            launch_turn_as(&m.engine, &live, spec, LaunchMode::Warm)
                .await
                .is_err()
        );
    }
    let failed = wait_turn_finished(&mut rx, &child, Some(&tid.to_string())).await?;
    assert!(matches!(
        failed.event,
        Event::TurnFinished {
            ok: false,
            interrupted: false,
            ..
        }
    ));
    let done = wait_turn_finished(&mut rx, &child, None).await?;
    assert!(matches!(done.event, Event::TurnFinished { ok: true, .. }));
    assert_eq!(*h.sent.lock().await, ["系统提醒"]);
    assert_eq!(m.get_session(&child).await?.status, SessionStatus::Idle);
    Ok(())
}

#[tokio::test]
async fn failed_send_detaches_dirty_driver_without_waiting_for_the_idle_sweep() -> TestResult {
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let m = &h.manager;
    let live = m.live_for(&sid).await?;
    let _action = live.action.lock().await;
    live.ensure_driver(&m.engine).await?;
    live.inner.lock().await.mcp_dirty = true;
    let spec = TurnSpec::chat("[LAUNCH_ERR]", Vec::new(), true);
    assert!(
        launch_turn_as(&m.engine, &live, spec, LaunchMode::Warm)
            .await
            .is_err()
    );
    let state = live.inner.lock().await;
    assert!(state.driver.is_none() && !state.mcp_dirty);
    assert!(state.turn_id().is_none());
    assert_eq!(state.session.status, SessionStatus::Error);
    Ok(())
}

#[tokio::test]
async fn system_turn_after_disconnect_carries_unfinished_request_with_neutral_label() -> TestResult
{
    let h = setup().await?;
    let (sid, _) = create_parent_and_child(&h, "子会话").await?;
    let mut rx = block(&h, &sid).await?;
    queue(&h, &sid, "[CRASH]").await?;
    assert!(
        h.manager
            .send_system_message(&sid, "系统提醒".into())
            .await?
    );
    h.manager
        .respond_approval(&sid, "ap-1", ApprovalDecision::Allow)
        .await?;
    wait_turn_finished(&mut rx, &sid, None).await?;
    let crash = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(
        matches!(crash.event, Event::TurnFinished { error: Some(err), .. } if err.code == ErrorCode::AgentExited)
    );
    // AgentExited 异常退出后不再自动续跑 system_queue，保持 Held 状态等待用户后续操作。
    {
        let live = h.manager.live_for(&sid).await?;
        let _action = live.action.lock().await;
        let state = live.inner.lock().await;
        assert_eq!(state.gate, crate::sessions::queue_state::QueueGate::Held);
        assert_eq!(state.system_queue.len(), 1);
    }
    assert_eq!(h.sent.lock().await.len(), 2);

    // 显式在空闲/断流态发起一次系统唤醒轮：它携带未完成用户请求且使用中性标签 `[本轮最新输入]`。
    assert!(
        !h.manager
            .send_system_message(&sid, "显式系统提醒".into())
            .await?
    );
    let done = wait_turn_finished(&mut rx, &sid, None).await?;
    assert!(matches!(done.event, Event::TurnFinished { ok: true, .. }));
    let sent = h.sent.lock().await;
    assert_eq!(sent.len(), 3);
    assert!(sent[2].contains("[用户未完成请求]\n[CRASH]"), "{}", sent[2]);
    assert!(
        sent[2].ends_with("[本轮最新输入]\n显式系统提醒"),
        "{}",
        sent[2]
    );
    drop(sent);

    // 用户后续发新消息才解闸，待新消息完成后顺序续跑此前因 AgentExited 搁置的「系统提醒」。
    h.manager
        .send_message(&sid, "用户继续", Vec::new(), false)
        .await?;
    for _ in 0..2 {
        let done = wait_turn_finished(&mut rx, &sid, None).await?;
        assert!(matches!(done.event, Event::TurnFinished { ok: true, .. }));
    }
    let sent = h.sent.lock().await;
    assert_eq!(sent.len(), 5);
    assert!(sent[3].ends_with("用户继续"));
    assert_eq!(sent[4], "系统提醒");
    Ok(())
}

#[tokio::test]
async fn read_collab_turn_survives_over_8192_non_text_events_without_losing_tail() -> TestResult {
    let h = setup().await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "长轮次子会话").await?;
    let turn_id = Uuid::new_v4().to_string();
    let start = h
        .store
        .append_event(
            Some(&child_id),
            Event::TurnStarted {
                turn_id: turn_id.clone(),
                kind: TurnKind::Chat,
            },
        )
        .await?;
    // 写入 8500 条高频非正文思考事件，远超 32 页 × 256 = 8192 条上限。
    for _ in 0..8_500 {
        h.store
            .append_event(
                Some(&child_id),
                Event::ThinkingDelta {
                    text: "t".to_owned(),
                },
            )
            .await?;
    }
    h.store
        .append_event(
            Some(&child_id),
            Event::TextDelta {
                text: "FINAL-ANSWER".to_owned(),
            },
        )
        .await?;
    let end = h
        .store
        .append_event(
            Some(&child_id),
            Event::TurnFinished {
                turn_id: turn_id.clone(),
                ok: true,
                interrupted: false,
                error: None,
                duration_ms: 10,
                wait_ms: 0,
                model: None,
                provider: None,
                usage: None,
            },
        )
        .await?;
    h.store
        .upsert_collab_turn(&mesh_protocol::CollabTurn {
            turn_id: turn_id.clone(),
            parent_id: parent_id.clone(),
            child_id: child_id.clone(),
            round: 1,
            status: CollabTurnStatus::Done,
            start_seq: Some(start.seq),
            end_seq: Some(end.seq),
            summary: None,
            error: None,
            handled_at: None,
            created_at: 10,
            finished_at: Some(20),
        })
        .await?;
    let snap = h
        .manager
        .read_collab_turn(&parent_id, &child_id, Some(&turn_id), None)
        .await?;
    assert_eq!(snap.text, "FINAL-ANSWER");
    assert!(!snap.truncated);
    Ok(())
}

#[tokio::test]
async fn restore_parent_skips_zero_turn_orphan_child_and_archive_owned_child_handles_terminal()
-> TestResult {
    let h = setup().await?;
    set_delegated(
        &h.store,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-a".into()])]),
    )
    .await?;
    let (parent_id, real_child) = create_parent_and_child(&h, "正常子会话").await?;
    let orphan_child =
        create_child(&h, &parent_id, "孤儿子会话", "mock-a", PermissionMode::Auto).await?;
    let mut rx = h.manager.subscribe();

    // 正常子会话先完成第 1 轮（Done 未处理），再进入第 2 轮（Running）。
    let t_done = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &real_child, t_done, "done-round")
        .await?;
    wait_turn_finished(&mut rx, &real_child, Some(&t_done.to_string())).await?;
    let t_run = Uuid::new_v4();
    h.manager
        .dispatch_collab_turn(&parent_id, &real_child, t_run, "[BLOCK]")
        .await?;
    wait_event(&mut rx, |e| {
        e.session_id.as_deref() == Some(real_child.as_str())
            && matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;

    // P2-7: 单独归档子会话时，已终态 Done 轮次须经 mark_collab_turns_handled 标已处理，Running 变 Interrupted。
    h.manager
        .archive_owned_child(&parent_id, &real_child)
        .await?;
    let done_row = h
        .store
        .get_collab_turn(&parent_id, &real_child, Some(&t_done.to_string()))
        .await?
        .ok_or("缺少已完成轮次")?;
    assert_eq!(done_row.status, CollabTurnStatus::Done);
    assert!(done_row.handled_at.is_some(), "终态未处理轮次必须标已处理");
    let run_row = h
        .store
        .get_collab_turn(&parent_id, &real_child, Some(&t_run.to_string()))
        .await?
        .ok_or("缺少中断轮次")?;
    assert_eq!(run_row.status, CollabTurnStatus::Interrupted);
    assert!(run_row.handled_at.is_some());
    assert!(
        h.store
            .list_collab_turns(&parent_id, Some(&real_child), true)
            .await?
            .is_empty()
    );

    // P2-6: 孤儿子会话（0 协作轮次、0 对话事件）被单独归档后，归档再恢复父会话时不得被复活。
    h.manager
        .archive_owned_child(&parent_id, &orphan_child)
        .await?;
    assert!(h.manager.archive_session(&parent_id, true).await?.archived);
    assert!(!h.manager.archive_session(&parent_id, false).await?.archived);
    assert!(
        !h.manager.get_session(&real_child).await?.archived,
        "有协作轮次的子会话应随父恢复"
    );
    assert!(
        h.manager.get_session(&orphan_child).await?.archived,
        "0 协作轮次的孤儿子会话不得被父恢复复活"
    );
    Ok(())
}

struct FailAppendEventStore(Arc<SqliteStore>);

macro_rules! impl_fail_append_store {
    ($(async fn $name:ident(&self $(, $arg:ident: $ty:ty)*) -> Result<$ret:ty, crate::storage::StoreError>;)*) => {
        #[async_trait]
        impl Store for FailAppendEventStore {
            async fn append_event(
                &self,
                _: Option<&str>,
                _: Event,
            ) -> Result<EventEnvelope, crate::storage::StoreError> {
                Err(crate::storage::StoreError::Query("模拟 TurnFinished 写盘失败".into()))
            }
            async fn get_collab_turn(
                &self,
                p: &str,
                c: &str,
                t: Option<&str>,
            ) -> Result<Option<mesh_protocol::CollabTurn>, crate::storage::StoreError> {
                self.0.get_collab_turn(p, c, t).await
            }
            async fn upsert_collab_turn(
                &self,
                turn: &mesh_protocol::CollabTurn,
            ) -> Result<mesh_protocol::CollabTurn, crate::storage::StoreError> {
                self.0.upsert_collab_turn(turn).await
            }
            async fn get_session(
                &self,
                id: &str,
            ) -> Result<Option<mesh_protocol::Session>, crate::storage::StoreError> {
                self.0.get_session(id).await
            }
            $(
                async fn $name(&self $(, $arg: $ty)*) -> Result<$ret, crate::storage::StoreError> {
                    $(let _ = $arg;)*
                    Err(crate::storage::StoreError::Query("测试桩未调用".into()))
                }
            )*
        }
    };
}

impl_fail_append_store! {
    async fn get_meta(&self, a: &str) -> Result<Option<String>, crate::storage::StoreError>;
    async fn set_meta(&self, a: &str, b: &str) -> Result<(), crate::storage::StoreError>;
    async fn set_meta_batch(&self, a: &[(&str, &str)]) -> Result<(), crate::storage::StoreError>;
    async fn save_session(&self, a: &mesh_protocol::Session) -> Result<(), crate::storage::StoreError>;
    async fn get_agent_profiles(&self, a: &str) -> Result<Vec<crate::storage::AgentProfile>, crate::storage::StoreError>;
    async fn save_session_switch_events(&self, a: &mesh_protocol::Session, b: &[crate::storage::AgentProfile], c: Vec<Event>) -> Result<Vec<EventEnvelope>, crate::storage::StoreError>;
    async fn save_session_events_and_resume(&self, a: &mesh_protocol::Session, b: Vec<Event>, c: bool) -> Result<Vec<EventEnvelope>, crate::storage::StoreError>;
    async fn list_sessions(&self, a: bool, b: Option<&str>) -> Result<Vec<mesh_protocol::Session>, crate::storage::StoreError>;
    async fn reset_busy_sessions(&self, a: i64) -> Result<Vec<String>, crate::storage::StoreError>;
    async fn list_child_sessions(&self, a: &str, b: bool) -> Result<Vec<mesh_protocol::Session>, crate::storage::StoreError>;
    async fn is_auto_continue_paused(&self, a: &str) -> Result<bool, crate::storage::StoreError>;
    async fn set_auto_continue_paused(&self, a: &str, b: bool) -> Result<bool, crate::storage::StoreError>;
    async fn try_pause_auto_continue(&self, a: &str) -> Result<bool, crate::storage::StoreError>;
    async fn next_collab_round(&self, a: &str, b: &str, c: &str) -> Result<Option<u32>, crate::storage::StoreError>;
    async fn list_collab_turns(&self, a: &str, b: Option<&str>, c: bool) -> Result<Vec<mesh_protocol::CollabTurn>, crate::storage::StoreError>;
    async fn mark_collab_turns_handled(&self, a: &str, b: &[String], c: i64) -> Result<Vec<mesh_protocol::CollabTurn>, crate::storage::StoreError>;
    async fn close_and_handle_parent_collab_turns(&self, a: &str, b: i64) -> Result<(), crate::storage::StoreError>;
    async fn list_events_since(&self, a: u64, b: u32) -> Result<Vec<EventEnvelope>, crate::storage::StoreError>;
    async fn list_recent_events(&self, a: Option<u64>, b: u32) -> Result<Vec<EventEnvelope>, crate::storage::StoreError>;
    async fn recent_event_headers(&self, a:u64,b:u32)->Result<Vec<(u64,Option<String>,String)>, crate::storage::StoreError>;
    async fn history_candidates(&self, a: &str, b: Option<u64>, c: u32) -> Result<Vec<EventEnvelope>, crate::storage::StoreError>;
    async fn finish_history_page(&self, a:Vec<EventEnvelope>,b:usize)->Result<(Vec<EventEnvelope>,bool),crate::storage::StoreError>;
    async fn list_session_events_before(&self, a: &str, b: Option<u64>, c: u32) -> Result<Vec<EventEnvelope>, crate::storage::StoreError>;
    async fn list_session_events_range(&self, a: &str, b: Option<u64>, c: Option<u64>, d: u32) -> Result<Vec<EventEnvelope>, crate::storage::StoreError>;
    async fn list_session_events_range_by_types(&self, a: &str, b: Option<u64>, c: Option<u64>, d: &[&str], e: u32) -> Result<Vec<EventEnvelope>, crate::storage::StoreError>;
    async fn latest_seq(&self) -> Result<u64, crate::storage::StoreError>;
    async fn scan_session_telemetry_events(&self, a: &str, b: u64, c: u64, visit: &mut (dyn FnMut(EventEnvelope) + Send)) -> Result<(), crate::storage::StoreError>;
    async fn save_link(&self, a: &crate::storage::StoredLink) -> Result<(), crate::storage::StoreError>;
    async fn get_link(&self, a: &str) -> Result<Option<mesh_protocol::LinkInfo>, crate::storage::StoreError>;
    async fn find_link_by_token_hash(&self, a: &str) -> Result<Option<crate::storage::StoredLink>, crate::storage::StoreError>;
    async fn list_links(&self) -> Result<Vec<mesh_protocol::LinkInfo>, crate::storage::StoreError>;
    async fn touch_link(&self, a: &str, b: i64) -> Result<(), crate::storage::StoreError>;
    async fn rename_link(&self, a: &str, b: &str) -> Result<bool, crate::storage::StoreError>;
    async fn delete_link(&self, a: &str) -> Result<bool, crate::storage::StoreError>;
    async fn list_external_mcps(&self) -> Result<Vec<mesh_protocol::ExternalMcpServer>, crate::storage::StoreError>;
    async fn save_external_mcp(&self, a: &mesh_protocol::ExternalMcpServer) -> Result<(), crate::storage::StoreError>;
    async fn delete_external_mcp(&self, a: &str) -> Result<bool, crate::storage::StoreError>;
}

#[tokio::test]
async fn publish_turn_finished_does_not_mark_collab_done_when_event_append_fails() -> TestResult {
    let h = setup().await?;
    let (parent_id, child_id) = create_parent_and_child(&h, "子会话").await?;
    let turn_id = Uuid::new_v4().to_string();
    h.store
        .upsert_collab_turn(&mesh_protocol::CollabTurn {
            turn_id: turn_id.clone(),
            parent_id: parent_id.clone(),
            child_id: child_id.clone(),
            round: 1,
            status: CollabTurnStatus::Running,
            start_seq: Some(1),
            end_seq: None,
            summary: None,
            error: None,
            handled_at: None,
            created_at: 10,
            finished_at: None,
        })
        .await?;
    let child_session = h.manager.get_session(&child_id).await?;
    let fail_store: Arc<dyn Store> = Arc::new(FailAppendEventStore(Arc::clone(&h.store)));
    let fail_mgr = SessionManager::new(
        fail_store,
        Arc::new(ProviderRegistry::new()),
        h.dir.join("fail-data"),
    );
    let finished = crate::sessions::live::FinishedTurn {
        rev: 1,
        session: child_session,
        turn_id: turn_id.clone(),
        duration_ms: 5,
        wait_ms: 0,
        model_label: "mock-a".into(),
        provider: ProviderKind::Mock,
        emit_compact_boundary: false,
    };
    let outcome = crate::sessions::turn::TurnOutcome {
        ok: true,
        interrupted: false,
        error: None,
        usage: None,
    };
    let res = crate::sessions::collab::publish_turn_finished(
        &fail_mgr.engine,
        &finished,
        outcome,
        Some(crate::sessions::collab::CollabFinish {
            parent_id: &parent_id,
            force_handled: false,
        }),
    )
    .await;
    assert!(res.is_err(), "append_event 失败必须向上报错");
    let turn = h
        .store
        .get_collab_turn(&parent_id, &child_id, Some(&turn_id))
        .await?
        .ok_or("缺少协作轮次")?;
    assert_eq!(
        turn.status,
        CollabTurnStatus::Running,
        "TurnFinished 未落盘时不得静默写入未广播的 Done 状态"
    );
    Ok(())
}
