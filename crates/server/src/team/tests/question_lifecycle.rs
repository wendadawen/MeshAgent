//! 协作提问生命周期回归：子会话打断、失败/退流、同步/异步提问终态、父失败与迟到事件防复活。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mesh_protocol::{
    ApprovalDecision, ErrorCode, Event, EventEnvelope, PermissionMode, ProviderInfo, ProviderKind,
    QuestionOption, SessionStatus, TurnKind,
};
use mesh_providers::{
    DriverEvent, DriverSession, MockDriver, ProviderError, ProviderRegistry, SessionDriver,
    SessionLaunchSpec, TurnInput,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, broadcast, mpsc};
use uuid::Uuid;

use super::{
    TeamCoordinator, count_parent_system_turns, create_parent, make_harness, set_delegated_models,
    spawn_mock_child, wait_session_ev,
};
use crate::sessions::SessionManager;
use crate::storage::{SqliteStore, Store};

pub(super) fn err(e: impl ToString) -> String {
    e.to_string()
}

pub(super) struct ScriptedDriver {
    pub inner: MockDriver,
    pub release: Arc<Notify>,
}

struct ScriptedSession {
    inner: Box<dyn DriverSession>,
    tx: Arc<Mutex<Option<mpsc::UnboundedSender<DriverEvent>>>>,
    fwd_handle: tokio::task::JoinHandle<()>,
    release: Arc<Notify>,
}

#[async_trait]
impl SessionDriver for ScriptedDriver {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Mock
    }

    async fn probe(&self) -> ProviderInfo {
        self.inner.probe().await
    }

    async fn open(
        &self,
        spec: SessionLaunchSpec,
    ) -> Result<(Box<dyn DriverSession>, mpsc::UnboundedReceiver<DriverEvent>), ProviderError> {
        let (inner, mut inner_rx) = self.inner.open(spec).await?;
        let (tx_raw, out_rx) = mpsc::unbounded_channel();
        let tx = Arc::new(Mutex::new(Some(tx_raw)));
        let fwd_slot = Arc::clone(&tx);
        let fwd_handle = tokio::spawn(async move {
            while let Some(ev) = inner_rx.recv().await {
                let guard = fwd_slot.lock().await;
                let Some(sender) = guard.as_ref() else {
                    break;
                };
                if sender.send(ev).is_err() {
                    break;
                }
            }
        });
        Ok((
            Box::new(ScriptedSession {
                inner,
                tx,
                fwd_handle,
                release: Arc::clone(&self.release),
            }),
            out_rx,
        ))
    }
}

#[async_trait]
impl DriverSession for ScriptedSession {
    async fn send_turn(&self, input: TurnInput) -> Result<(), ProviderError> {
        let text = input.text.clone();
        let scripted = [
            "[fail_after_question]",
            "[drop_after_question]",
            "[done_without_answer]",
            "[deferred_question]",
            "[fail_on_signal]",
            "[double_finish]",
            "[late_finish_after_stop]",
        ]
        .iter()
        .any(|k| text.contains(k));
        if !scripted {
            return self.inner.send_turn(input).await;
        }
        let (tx_slot, release) = (Arc::clone(&self.tx), Arc::clone(&self.release));
        tokio::spawn(async move {
            let emit = |ev: DriverEvent| async {
                if let Some(sender) = tx_slot.lock().await.as_ref() {
                    let _ = sender.send(ev);
                }
            };
            let finish = |ok: bool| DriverEvent::TurnFinished {
                ok,
                interrupted: false,
                error: (!ok).then(|| ErrorCode::TurnFailed.into()),
                usage: None,
            };
            if text.contains("[double_finish]") {
                emit(DriverEvent::TextDelta {
                    text: "double-finish-body".into(),
                })
                .await;
                emit(finish(true)).await;
                emit(finish(true)).await;
                // 同一管道里的后续事件作为屏障，不靠延时猜测结束帧是否已处理。
                emit(DriverEvent::ContextUpdated {
                    used: 123,
                    limit: Some(1_000),
                })
                .await;
                return;
            }
            if text.contains("[late_finish_after_stop]") {
                let late_tx = tx_slot.lock().await.clone();
                if let Some(sender) = late_tx.as_ref() {
                    let _ = sender.send(DriverEvent::TextDelta {
                        text: "before-archive-body".into(),
                    });
                }
                release.notified().await;
                if let Some(sender) = late_tx.as_ref() {
                    let _ = sender.send(finish(true));
                }
                return;
            }
            if text.contains("[fail_on_signal]") {
                release.notified().await;
                emit(finish(false)).await;
                return;
            }
            let deferred = text.contains("[deferred_question]");
            emit(DriverEvent::QuestionRequested {
                question_id: format!("q-script-{}", Uuid::new_v4()),
                items: vec![mesh_protocol::QuestionItem {
                    id: "q1".into(),
                    prompt: "请确认继续方案？".into(),
                    options: vec![QuestionOption {
                        id: "a".into(),
                        label: "继续".into(),
                    }],
                    multi_select: false,
                }],
                deferred,
            })
            .await;
            if deferred {
                emit(finish(true)).await;
                return;
            }
            release.notified().await;
            if text.contains("[fail_after_question]") {
                emit(finish(false)).await;
            } else if text.contains("[done_without_answer]") {
                emit(finish(true)).await;
            } else if text.contains("[drop_after_question]") {
                let _ = tx_slot.lock().await.take();
            }
        });
        Ok(())
    }

    async fn respond_approval(&self, id: &str, dec: ApprovalDecision) -> Result<(), ProviderError> {
        self.inner.respond_approval(id, dec).await
    }

    async fn respond_question(&self, id: &str, ans: &str) -> Result<(), ProviderError> {
        self.inner.respond_question(id, ans).await
    }

    async fn set_model(
        &self,
        m: &str,
        e: Option<&str>,
        f: bool,
        t: bool,
        c: Option<&str>,
    ) -> Result<(), ProviderError> {
        self.inner.set_model(m, e, f, t, c).await
    }

    async fn set_permission(&self, p: PermissionMode) -> Result<(), ProviderError> {
        self.inner.set_permission(p).await
    }

    async fn compact(&self) -> Result<(), ProviderError> {
        self.inner.compact().await
    }

    async fn interrupt(&self) -> Result<(), ProviderError> {
        self.inner.interrupt().await
    }

    async fn stop(&self) -> Result<(), ProviderError> {
        let _ = self.tx.lock().await.take();
        self.fwd_handle.abort();
        self.inner.stop().await
    }
}

async fn make_scripted_harness(
    escalation_timeout: Duration,
) -> Result<
    (
        Arc<SqliteStore>,
        Arc<SessionManager>,
        Arc<TeamCoordinator>,
        Arc<Notify>,
        PathBuf,
        PathBuf,
    ),
    String,
> {
    let base = std::env::temp_dir().join(format!("mesh-team-life-{}", Uuid::new_v4()));
    let (data_dir, work_dir) = (base.join("data"), base.join("work"));
    tokio::fs::create_dir_all(&data_dir).await.map_err(err)?;
    tokio::fs::create_dir_all(&work_dir).await.map_err(err)?;

    let store = Arc::new(SqliteStore::open_in_memory().await.map_err(err)?);
    let release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(ScriptedDriver {
        inner: MockDriver::new(),
        release: Arc::clone(&release),
    }));
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::new(providers),
        data_dir.clone(),
    ));
    let coord = TeamCoordinator::start_with_escalation_timeout(
        Arc::clone(&sessions),
        data_dir,
        escalation_timeout,
    )
    .await
    .map_err(err)?;
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;
    Ok((store, sessions, coord, release, work_dir, base))
}

fn extract_pending_ids(val: &Value) -> Vec<String> {
    val["pending_questions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| q["request_id"].as_str().map(str::to_owned))
        .collect()
}

pub(super) async fn child_pending_ids(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
) -> Result<Vec<String>, String> {
    let raw = coord
        .call_tool(parent_id, "mesh_team_list_children", &json!({}))
        .await?;
    let val: Value = serde_json::from_str(&raw).map_err(err)?;
    let child = val["children"]
        .as_array()
        .ok_or("缺少 children")?
        .iter()
        .find(|c| c["child_id"].as_str() == Some(child_id))
        .ok_or("未找到目标子会话")?;
    Ok(extract_pending_ids(child))
}

pub(super) async fn read_child_pending_ids(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
) -> Result<Vec<String>, String> {
    let raw = coord
        .call_tool(
            parent_id,
            "mesh_team_read_child",
            &json!({ "child_id": child_id }),
        )
        .await?;
    let val: Value = serde_json::from_str(&raw).map_err(err)?;
    Ok(extract_pending_ids(&val))
}

pub(super) async fn wait_child_has_question(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
    qid: &str,
) -> Result<(), String> {
    wait_child_pending(
        coord,
        parent_id,
        child_id,
        Duration::from_secs(3),
        |ids| ids.iter().any(|x| x == qid),
        "等待子提问入表",
    )
    .await
}

pub(super) async fn wait_child_no_questions(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
    label: &str,
) -> Result<(), String> {
    wait_child_pending(
        coord,
        parent_id,
        child_id,
        Duration::from_secs(2),
        |ids| ids.is_empty(),
        label,
    )
    .await
}

pub(super) async fn wait_child_pending<F>(
    coord: &Arc<TeamCoordinator>,
    parent_id: &str,
    child_id: &str,
    timeout: Duration,
    mut pred: F,
    label: &str,
) -> Result<(), String>
where
    F: FnMut(&[String]) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let ids = child_pending_ids(coord, parent_id, child_id).await?;
        if pred(&ids) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{label}超时，当前 pending_questions={ids:?}"));
        }
        tokio::task::yield_now().await;
    }
}

pub(super) async fn wait_awaiting_question(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
) -> Result<(String, String), String> {
    let ev = wait_session_ev(
        rx,
        sid,
        |e| matches!(e, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    match ev.event {
        Event::QuestionRequested { request } => Ok((request.id.clone(), request.summary())),
        _ => Err("预期 QuestionRequested".into()),
    }
}

pub(super) async fn system_turn_count(
    sessions: &SessionManager,
    sid: &str,
) -> Result<usize, String> {
    Ok(sessions
        .get_session_detail(sid, None, Some(200))
        .await
        .map_err(err)?
        .events
        .iter()
        .filter(|e| {
            matches!(
                e.event,
                Event::TurnStarted {
                    kind: TurnKind::System,
                    ..
                }
            )
        })
        .count())
}

#[tokio::test]
async fn child_interrupt_clears_pending_question_without_spurious_wake() -> Result<(), String> {
    let (store, sessions, coord, work_dir, base) = make_harness(Duration::from_secs(30)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(&sessions, &work_dir, "打断清理父", PermissionMode::Auto).await?;

    sessions
        .send_message(&parent.id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(err)?;
    let gate_ev = wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::QuestionRequested { .. })
    })
    .await?;
    let Event::QuestionRequested { request: gate } = gate_ev.event else {
        return Err("预期父门控提问".into());
    };

    let (child_id, _) = spawn_mock_child(&coord, &parent.id, "打断子", "[ask_question]").await?;
    let (qid, _) = wait_awaiting_question(&mut rx, &child_id).await?;
    wait_child_has_question(&coord, &parent.id, &child_id, &qid).await?;

    coord
        .call_tool(
            &parent.id,
            "mesh_team_stop_child",
            &json!({ "child_id": child_id }),
        )
        .await?;
    wait_session_ev(&mut rx, &child_id, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;

    wait_child_no_questions(&coord, &parent.id, &child_id, "等待打断清理待处理提问").await?;
    assert!(
        read_child_pending_ids(&coord, &parent.id, &child_id)
            .await?
            .is_empty()
    );

    sessions
        .respond_question(&parent.id, &gate.id, "放行")
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx, &parent.id, "after-child-interrupt").await?,
        0,
        "子会话打断后的失效提问不得触发父会话唤醒"
    );

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn child_failure_driver_exit_and_sync_finish_clear_while_deferred_survives()
-> Result<(), String> {
    let (store, sessions, coord, release, work_dir, base) =
        make_scripted_harness(Duration::from_secs(30)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(&sessions, &work_dir, "失败清理父", PermissionMode::Auto).await?;

    for (title, marker, expect_ok) in [
        ("失败子", "[fail_after_question]", false),
        ("退流子", "[drop_after_question]", false),
        ("同步结束子", "[done_without_answer]", true),
    ] {
        let (cid, tid) = spawn_mock_child(&coord, &parent.id, title, marker).await?;
        let (qid, _) = wait_awaiting_question(&mut rx, &cid).await?;
        wait_child_has_question(&coord, &parent.id, &cid, &qid).await?;
        wait_session_ev(&mut rx, &parent.id, |ev| {
            matches!(ev, Event::TurnFinished { ok: true, .. })
        })
        .await?;
        release.notify_one();
        wait_session_ev(&mut rx, &cid, |ev| {
            matches!(ev, Event::TurnFinished { turn_id, ok, .. } if turn_id == &tid && *ok == expect_ok)
        })
        .await?;
        wait_child_no_questions(&coord, &parent.id, &cid, title).await?;
        assert!(
            read_child_pending_ids(&coord, &parent.id, &cid)
                .await?
                .is_empty(),
            "{title} 终态后 read_child 不得残留待处理提问"
        );
        wait_session_ev(&mut rx, &parent.id, |ev| {
            matches!(ev, Event::TurnFinished { ok: true, .. })
        })
        .await?;
    }

    let (def_child, def_turn) =
        spawn_mock_child(&coord, &parent.id, "异步提问子", "[deferred_question]").await?;
    let (def_qid, _) = wait_awaiting_question(&mut rx, &def_child).await?;
    wait_session_ev(
        &mut rx,
        &def_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &def_turn),
    )
    .await?;
    wait_child_has_question(&coord, &parent.id, &def_child, &def_qid).await?;

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn parent_failure_escalates_question_without_waking_parent() -> Result<(), String> {
    let (store, sessions, coord, release, work_dir, base) =
        make_scripted_harness(Duration::from_secs(30)).await?;
    set_delegated_models(
        &store,
        &sessions,
        &coord,
        BTreeMap::from([(ProviderKind::Mock, vec!["mock-fast".into()])]),
    )
    .await?;
    let mut rx = sessions.subscribe();
    let parent = create_parent(&sessions, &work_dir, "失败父", PermissionMode::Auto).await?;

    sessions
        .send_message(&parent.id, "[fail_on_signal]", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnStarted { .. })
    })
    .await?;

    let (child_id, _) = spawn_mock_child(&coord, &parent.id, "提问子", "[ask_question]").await?;
    let (qid, _) = wait_awaiting_question(&mut rx, &child_id).await?;
    wait_child_has_question(&coord, &parent.id, &child_id, &qid).await?;

    release.notify_one();
    wait_session_ev(&mut rx, &parent.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    wait_session_ev(
        &mut rx,
        &child_id,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &qid),
    )
    .await?;
    wait_child_no_questions(&coord, &parent.id, &child_id, "等待父失败后清理提问").await?;
    assert_eq!(
        sessions.get_session(&parent.id).await.map_err(err)?.status,
        SessionStatus::Error
    );
    assert_eq!(
        system_turn_count(&sessions, &parent.id).await?,
        0,
        "父会话失败时绝不得被错误唤醒"
    );

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}
