//! 滞后/延迟事件对账回归：清理失效提问、捕获丢失 deferred 提问、处理出错/暂停父会话、
//! 保护通道尾部未丢失新提问，以及补唤醒待处理提问且绝不重复或错误唤醒。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use mesh_protocol::{
    Event, EventEnvelope, HubScope, PermissionMode, ProviderKind, SessionStatus, TurnKind,
};
use mesh_providers::{MockDriver, ProviderRegistry};
use serde_json::json;
use tokio::sync::{Mutex, Notify, broadcast};
use uuid::Uuid;

use super::question_lifecycle::{
    ScriptedDriver, err, system_turn_count, wait_awaiting_question, wait_child_pending,
};
use super::{
    TeamCoordinator, count_parent_system_turns, create_parent, spawn_mock_child, wait_session_ev,
};
use crate::sessions::SessionManager;
use crate::storage::{SqliteStore, Store};
use crate::team::questions::{QuestionBook, WakeState};

impl QuestionBook {
    fn insert_tracked_for_test(
        &mut self,
        id: String,
        child: String,
        parent: String,
        prompt: String,
        deferred: bool,
        state: WakeState,
    ) {
        let epoch = self
            .register_incoming(&child, &id, &prompt, deferred)
            .expect("登记待答提问");
        assert!(self.activate(epoch, &parent).is_some());
        assert!(self.finish_wake(epoch, state));
    }
}

pub(super) async fn make_lag_harness(
    chan_cap: usize,
) -> Result<
    (
        Arc<SqliteStore>,
        Arc<SessionManager>,
        Arc<TeamCoordinator>,
        Arc<Notify>,
        broadcast::Sender<EventEnvelope>,
        broadcast::Receiver<EventEnvelope>,
        Arc<Notify>,
        PathBuf,
        PathBuf,
    ),
    String,
> {
    let base = std::env::temp_dir().join(format!("mesh-team-lag-{}", Uuid::new_v4()));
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
    let encoded = serde_json::to_string(&BTreeMap::from([(
        ProviderKind::Mock,
        vec!["mock-fast".to_owned()],
    )]))
    .map_err(err)?;
    store
        .set_meta("delegated_models", &encoded)
        .await
        .map_err(err)?;

    let (ev_tx, ev_rx) = broadcast::channel::<EventEnvelope>(chan_cap);
    let shutdown = Arc::new(Notify::new());
    let coord = Arc::new(TeamCoordinator {
        sessions: Arc::clone(&sessions),
        data_dir,
        rpc_addr: "127.0.0.1:0".parse().map_err(err)?,
        tokens: std::sync::Mutex::new(super::super::SessionTokenBook::default()),
        delegation_enabled: Arc::new(AtomicBool::new(true)),
        delegation_refresh: Mutex::new(true),
        escalation_timeout: Duration::from_secs(30),
        questions: Mutex::new(QuestionBook::default()),
        reconcile_lock: Mutex::new(()),
        reconcile_pending: AtomicBool::new(false),
        shutdown: Arc::clone(&shutdown),
    });
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;
    Ok((
        store, sessions, coord, release, ev_tx, ev_rx, shutdown, work_dir, base,
    ))
}

#[tokio::test]
async fn lag_reconcile_cleans_stale_escalates_lost_deferred_error_and_paused_parents()
-> Result<(), String> {
    let (store, sessions, coord, release, ev_tx, ev_rx, shutdown, work_dir, base) =
        make_lag_harness(4).await?;
    let mut real_rx = sessions.subscribe();
    let parent_ok = create_parent(&sessions, &work_dir, "滞后正常父", PermissionMode::Auto).await?;
    let parent_err =
        create_parent(&sessions, &work_dir, "滞后出错父", PermissionMode::Auto).await?;
    let parent_paused =
        create_parent(&sessions, &work_dir, "滞后暂停父", PermissionMode::Auto).await?;

    // A: 已入表但在滞后中丢失打断事件的失效提问 → 对账后必须清空。
    let (stale_child, _) =
        spawn_mock_child(&coord, &parent_ok.id, "失效子", "[ask_question]").await?;
    let (stale_qid, stale_prompt) = wait_awaiting_question(&mut real_rx, &stale_child).await?;
    coord.questions.lock().await.insert_tracked_for_test(
        stale_qid,
        stale_child.clone(),
        parent_ok.id.clone(),
        stale_prompt,
        false,
        WakeState::Deferred,
    );
    sessions
        .interrupt_session(&stale_child)
        .await
        .map_err(err)?;
    wait_session_ev(&mut real_rx, &stale_child, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;

    // B: 滞后丢失的 deferred 提问（子会话已回到 Idle，不是 WaitingApproval）→ 对账必须上报防死锁。
    let (def_child, def_turn) =
        spawn_mock_child(&coord, &parent_ok.id, "滞后异步子", "[deferred_question]").await?;
    let (def_qid, _) = wait_awaiting_question(&mut real_rx, &def_child).await?;
    wait_session_ev(
        &mut real_rx,
        &def_child,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &def_turn),
    )
    .await?;
    let _ = coord
        .call_tool(
            &parent_ok.id,
            "mesh_team_read_child",
            &json!({ "child_id": def_child, "turn_id": def_turn }),
        )
        .await?;

    // C: 已被追踪的提问对应的父会话在滞后中进入 Error → 对账必须立即上报并清理，0 误唤醒。
    sessions
        .send_message(&parent_err.id, "[fail_on_signal]", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_session_ev(&mut real_rx, &parent_err.id, |ev| {
        matches!(ev, Event::TurnStarted { .. })
    })
    .await?;
    let (err_child, _) =
        spawn_mock_child(&coord, &parent_err.id, "父错子", "[ask_question]").await?;
    let (err_qid, err_prompt) = wait_awaiting_question(&mut real_rx, &err_child).await?;
    coord.questions.lock().await.insert_tracked_for_test(
        err_qid.clone(),
        err_child.clone(),
        parent_err.id.clone(),
        err_prompt,
        false,
        WakeState::Notified,
    );
    release.notify_one();
    wait_session_ev(&mut real_rx, &parent_err.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    assert_eq!(
        sessions
            .get_session(&parent_err.id)
            .await
            .map_err(err)?
            .status,
        SessionStatus::Error
    );

    // D: 父会话在滞后中被打断暂停（auto_continue_paused=true），其已通知子提问必须转人工且 0 误唤醒。
    sessions
        .send_message(&parent_paused.id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_session_ev(&mut real_rx, &parent_paused.id, |ev| {
        matches!(ev, Event::QuestionRequested { .. })
    })
    .await?;
    let (paused_child, _) =
        spawn_mock_child(&coord, &parent_paused.id, "父停子", "[ask_question]").await?;
    let (paused_qid, paused_prompt) = wait_awaiting_question(&mut real_rx, &paused_child).await?;
    coord.questions.lock().await.insert_tracked_for_test(
        paused_qid.clone(),
        paused_child.clone(),
        parent_paused.id.clone(),
        paused_prompt,
        false,
        WakeState::Notified,
    );
    sessions
        .interrupt_session(&parent_paused.id)
        .await
        .map_err(err)?;
    wait_session_ev(&mut real_rx, &parent_paused.id, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;

    // 父会话空闲时选择停止全部，没有父 TurnFinished 可供推断，必须以已保存的暂停状态为准。
    let idle = create_parent(&sessions, &work_dir, "空闲暂停父", PermissionMode::Auto).await?;
    let (deferred, turn) =
        spawn_mock_child(&coord, &idle.id, "待答子", "[deferred_question]").await?;
    let (qid, prompt) = wait_awaiting_question(&mut real_rx, &deferred).await?;
    wait_session_ev(
        &mut real_rx,
        &deferred,
        |ev| matches!(ev, Event::TurnFinished { turn_id, ok: true, .. } if turn_id == &turn),
    )
    .await?;
    coord.questions.lock().await.insert_tracked_for_test(
        qid.clone(),
        deferred.clone(),
        idle.id.clone(),
        prompt,
        true,
        WakeState::Notified,
    );
    assert!(
        store
            .set_auto_continue_paused(&idle.id, true)
            .await
            .map_err(err)?
    );
    let mut rx_idle = sessions.subscribe();

    // 溢满容量为 4 的通道以真实触发 RecvError::Lagged → reconcile_after_lag。
    for seq in 1..=8u64 {
        let _ = ev_tx.send(EventEnvelope {
            seq,
            ts: seq as i64,
            session_id: None,
            event: Event::HubInvalidated {
                scope: HubScope::Links,
            },
        });
    }
    let (mut rx_def, mut rx_err, mut rx_paused) = (
        sessions.subscribe(),
        sessions.subscribe(),
        sessions.subscribe(),
    );
    // E: 归档父会话事件滞后丢失时，对账须吊销其遗留令牌。
    let archived_parent =
        create_parent(&sessions, &work_dir, "滞后归档父", PermissionMode::Auto).await?;
    let _ = coord.mcp_for_session(&archived_parent);
    assert!(coord.token_parent_ids().contains(&archived_parent.id));
    sessions
        .archive_session(&archived_parent.id, true)
        .await
        .map_err(err)?;
    let loop_coord = Arc::clone(&coord);
    let loop_stop = Arc::clone(&shutdown);
    tokio::spawn(async move {
        super::super::events::run_event_loop(loop_coord, ev_rx, loop_stop).await;
    });

    wait_session_ev(
        &mut rx_def,
        &def_child,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &def_qid),
    )
    .await?;
    wait_session_ev(
        &mut rx_err,
        &err_child,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &err_qid),
    )
    .await?;
    wait_session_ev(
        &mut rx_paused,
        &paused_child,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &paused_qid),
    )
    .await?;

    wait_session_ev(
        &mut rx_idle,
        &deferred,
        |ev| matches!(ev, Event::RequestEscalated { request_id } if request_id == &qid),
    )
    .await?;
    assert_eq!(system_turn_count(&sessions, &idle.id).await?, 0);

    wait_child_pending(
        &coord,
        &parent_ok.id,
        &stale_child,
        Duration::from_secs(2),
        |ids| ids.is_empty(),
        "失效提问清理",
    )
    .await?;
    wait_child_pending(
        &coord,
        &parent_err.id,
        &err_child,
        Duration::from_secs(2),
        |ids| ids.is_empty(),
        "出错父提问清理",
    )
    .await?;
    wait_child_pending(
        &coord,
        &parent_paused.id,
        &paused_child,
        Duration::from_secs(2),
        |ids| ids.is_empty(),
        "暂停父提问清理",
    )
    .await?;

    assert_eq!(system_turn_count(&sessions, &parent_err.id).await?, 0);
    assert_eq!(system_turn_count(&sessions, &parent_paused.id).await?, 0);
    assert!(
        !coord.token_parent_ids().contains(&archived_parent.id),
        "滞后对账后已归档父会话的令牌必须被吊销"
    );
    assert_eq!(
        count_parent_system_turns(&sessions, &mut real_rx, &parent_ok.id, "after-lag-ok").await?,
        0,
        "滞后对账后无有效待唤醒项时不得误唤醒正常父会话"
    );

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[tokio::test]
async fn lag_reconcile_preserves_buffered_fresh_question_and_wakes_deferred_once()
-> Result<(), String> {
    let (_store, sessions, coord, _release, ev_tx, ev_rx, shutdown, work_dir, base) =
        make_lag_harness(4).await?;
    let mut real_rx = sessions.subscribe();
    let parent_def =
        create_parent(&sessions, &work_dir, "滞后补唤醒父", PermissionMode::Auto).await?;
    let parent_fresh =
        create_parent(&sessions, &work_dir, "尾部新提问父", PermissionMode::Auto).await?;

    // 1. 此前因父忙 Deferred 的合法提问，滞后丢失父回到 Idle 事件 → 对账后补唤醒且仅唤醒 1 次。
    let (def_child, _) =
        spawn_mock_child(&coord, &parent_def.id, "待补唤醒子", "[ask_question]").await?;
    let (def_qid, def_prompt) = wait_awaiting_question(&mut real_rx, &def_child).await?;
    coord.questions.lock().await.insert_tracked_for_test(
        def_qid.clone(),
        def_child.clone(),
        parent_def.id.clone(),
        def_prompt,
        false,
        WakeState::Deferred,
    );

    // 2. 落在通道尾部（未在 lag 中丢失）的新 QuestionRequested → 对账绝不可抢先误升级给人。
    let (fresh_child, _) =
        spawn_mock_child(&coord, &parent_fresh.id, "尾部新提问子", "[ask_question]").await?;
    let fresh_ev = wait_session_ev(
        &mut real_rx,
        &fresh_child,
        |e| matches!(e, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    let Event::QuestionRequested {
        request: ref fresh_req,
    } = fresh_ev.event
    else {
        return Err("预期尾部新提问".into());
    };
    let fresh_qid = fresh_req.id.clone();

    // 3. 一条已随打断失效的子提问，紧接着模拟迟到 QuestionRequested 落在通道尾部 → 不得复活或误唤醒。
    let (late_child, _) =
        spawn_mock_child(&coord, &parent_fresh.id, "迟到失效子", "[ask_question]").await?;
    let late_ev = wait_session_ev(
        &mut real_rx,
        &late_child,
        |e| matches!(e, Event::QuestionRequested { request } if request.awaiting_parent),
    )
    .await?;
    sessions.interrupt_session(&late_child).await.map_err(err)?;
    wait_session_ev(&mut real_rx, &late_child, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                interrupted: true,
                ..
            }
        )
    })
    .await?;

    // 先灌 5 条噪声触发 Lagged，再把未丢失的 fresh_ev 与迟到的 late_ev 放进通道尾部（仍在容量 4 内）。
    for seq in 1..=5u64 {
        let _ = ev_tx.send(EventEnvelope {
            seq,
            ts: seq as i64,
            session_id: None,
            event: Event::HubInvalidated {
                scope: HubScope::Links,
            },
        });
    }
    let _ = ev_tx.send(fresh_ev);
    let _ = ev_tx.send(late_ev);

    let (mut rx_def, mut rx_fresh) = (sessions.subscribe(), sessions.subscribe());
    let loop_coord = Arc::clone(&coord);
    let loop_stop = Arc::clone(&shutdown);
    tokio::spawn(async move {
        super::super::events::run_event_loop(loop_coord, ev_rx, loop_stop).await;
    });

    // parent_def 应被补唤醒恰好 1 次。
    wait_session_ev(&mut rx_def, &parent_def.id, |ev| {
        matches!(
            ev,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(&mut rx_def, &parent_def.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(
        count_parent_system_turns(&sessions, &mut rx_def, &parent_def.id, "verify-once").await?,
        1,
        "滞后补唤醒的 Deferred 提问只允许唤醒父会话一次"
    );

    // fresh_child 应正常唤醒 parent_fresh 且提问仍归父会话管理（未被误升级给人）。
    wait_session_ev(&mut rx_fresh, &parent_fresh.id, |ev| {
        matches!(
            ev,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(&mut rx_fresh, &parent_fresh.id, |ev| {
        matches!(ev, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    wait_child_pending(
        &coord,
        &parent_fresh.id,
        &fresh_child,
        Duration::from_secs(2),
        |ids| ids.iter().any(|x| x == &fresh_qid),
        "等待尾部新提问保留在待处理表",
    )
    .await?;
    // 迟到失效提问不得复活残留。
    wait_child_pending(
        &coord,
        &parent_fresh.id,
        &late_child,
        Duration::from_secs(2),
        |ids| ids.is_empty(),
        "等待迟到失效提问保持为空",
    )
    .await?;
    // 父会话应能成功代答未被误升级的 fresh_qid。
    coord
        .call_tool(
            &parent_fresh.id,
            "mesh_team_decide_request",
            &json!({
                "child_id": fresh_child,
                "request_id": fresh_qid,
                "action": "answer",
                "answer": "未被误升级可正常代答"
            }),
        )
        .await?;

    coord.shutdown();
    let _ = std::fs::remove_dir_all(base);
    Ok(())
}

#[test]
fn question_book_prevents_resurrection_timeout_race_and_new_prune() {
    use std::collections::HashSet;

    let mut book = QuestionBook::default();
    let ep1 = book
        .register_incoming("c1", "q1", "p1", false)
        .unwrap_or(u64::MAX);
    book.clear_for_child("c1", false);
    assert!(book.activate(ep1, "p").is_none(), "已清理提问不得复活");

    let ep2 = book
        .register_incoming("c2", "q2", "p2", false)
        .unwrap_or(u64::MAX);
    assert!(book.activate(ep2, "p").is_some());
    assert!(book.finish_wake(ep2, WakeState::Deferred));
    assert!(book.remove(ep2).is_some());
    assert!(
        book.claim_deferred_for_parent("p").is_none(),
        "超时移除后不得被认领唤醒"
    );

    let ep3 = book
        .register_incoming("c3", "q3", "p3", false)
        .unwrap_or(u64::MAX);
    let cutoff = book.current_epoch();
    let ep4 = book
        .register_incoming("c4", "q4", "p4", false)
        .unwrap_or(u64::MAX);
    book.prune_before(cutoff, &HashSet::new());
    assert!(book.find("c3", "q3").is_none() && ep3 < cutoff);
    assert!(book.activate(ep4, "p").is_some());
    assert!(ep4 >= cutoff);
}

#[test]
fn same_question_id_is_local_to_each_child() {
    let mut book = QuestionBook::default();
    let a = book
        .register_incoming("a", "shared", "first", true)
        .expect("第一项");
    let b = book
        .register_incoming("b", "shared", "second", true)
        .expect("另一会话可复用 ID");
    assert!(book.activate(a, "p").is_some());
    assert!(book.activate(b, "p").is_some());
    book.clear_for_child("a", false);
    assert_eq!(
        book.list_for_parent_child("p", "b"),
        [("shared".into(), "second".into())]
    );
}
