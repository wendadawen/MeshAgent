//! 子会话提问只找父会话：插话、暂停计时、超时代答、用户抢答与重启，全程不打扰用户。

use std::sync::Arc;
use std::time::Duration;

use mesh_protocol::{
    ApprovalDecision, DecisionActor, Event, PermissionMode, Session, SessionStatus, TurnKind,
};
use mesh_providers::{DriverEvent, ProviderError};
use serde_json::json;
use tokio::sync::{Notify, broadcast, mpsc};

use super::question_lifecycle::scripted_mock_driver;
use super::*;
use crate::sessions::test_support::fake_driver::TurnContext;
use crate::team::events_wake::sync_parent;
use crate::team::questions::Clock;
use crate::util::lock_unpoisoned;

const NOTICE: &str = "协作提问待处理";

type ParentTurn = Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<DriverEvent>>>>;

/// `[work]` 让回合一直执行，直到测试手动收尾。
struct Rig {
    h: TeamHarness,
    turn: ParentTurn,
    steered: Arc<Mutex<Vec<String>>>,
    log: Arc<Mutex<Vec<String>>>,
    steering: Arc<Notify>,
}

impl Rig {
    async fn new(native_steer: bool, steer_ends_turn: bool) -> Result<Self, String> {
        let turn = ParentTurn::default();
        let steering = Arc::new(Notify::new());
        let slot = Arc::clone(&turn);
        let entered = Arc::clone(&steering);
        let cfg = FakeDriverConfig {
            native_steer,
            turn_hook: Some(Arc::new(move |ctx: &TurnContext<'_>| {
                let working = ctx.text.ends_with("[work]");
                if working {
                    *lock_unpoisoned(&slot) = ctx.clone_tx();
                }
                Ok(working)
            })),
            steer_hook: Some(Arc::new(move |ctx: &TurnContext<'_>| {
                entered.notify_one();
                if steer_ends_turn {
                    ctx.finish(true);
                    return Err(ProviderError::Unsupported("轮次已结束".into()));
                }
                Ok(true)
            })),
            ..FakeDriverConfig::wrapping_mock()
        };
        let (steered, log) = (Arc::clone(&cfg.steered), Arc::clone(&cfg.log));
        let h = make_team_harness(vec![Arc::new(FakeDriver::from_config(cfg))]).await?;
        h.grant_mock_fast().await?;
        Ok(Self {
            h,
            turn,
            steered,
            log,
            steering,
        })
    }

    async fn working_parent(
        &self,
        rx: &mut broadcast::Receiver<EventEnvelope>,
    ) -> Result<Session, String> {
        let parent = self.h.create_parent("忙父", PermissionMode::Auto).await?;
        self.h
            .manager
            .send_message(&parent.id, "[work]", Vec::new(), false)
            .await
            .map_err(err)?;
        wait_session_ev(rx, &parent.id, |e| matches!(e, Event::TurnStarted { .. })).await?;
        // 冷启动先发开始事件，等驱动真正接手本轮。
        until("父回合执行", async || {
            lock_unpoisoned(&self.turn).is_some()
        })
        .await?;
        Ok(parent)
    }

    fn finish_parent(&self) -> Result<(), String> {
        let tx = lock_unpoisoned(&self.turn).take().ok_or("父回合未在执行")?;
        tx.send(DriverEvent::TurnFinished {
            ok: true,
            interrupted: false,
            error: None,
            usage: None,
        })
        .map_err(err)
    }

    async fn notices(&self) -> usize {
        let sent = self.log.lock().await;
        sent.iter().filter(|t| t.contains(NOTICE)).count()
    }
}

struct Asked {
    child: String,
    request: String,
    key: (String, String, i64),
}

async fn ask(
    h: &TeamHarness,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    parent: &str,
    task: &str,
) -> Result<Asked, String> {
    let (child, _) = h.spawn_mock_child(parent, "问", task).await?;
    let q = wait_question_request(rx, &child, Some(true)).await?;
    let key = (child.clone(), q.id.clone(), q.created_at);
    until("登记计时", async || h.coord.question(&key).is_some()).await?;
    Ok(Asked {
        child,
        request: q.id,
        key,
    })
}

async fn until(label: &str, mut done: impl AsyncFnMut() -> bool) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !done().await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| format!("等待超时: {label}"))
}

/// 只在需要时拨动时钟，避免自动推进打乱数据库线程。
async fn advance(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    tokio::time::resume();
}

async fn assert_user_untouched(sessions: &SessionManager, child: &str) -> Result<(), String> {
    let (approvals, questions, _) = sessions.list_pending().await;
    assert!(questions.is_empty(), "不得进入用户待处理: {questions:?}");
    assert!(approvals.iter().all(|a| a.session_id != child));
    let session = sessions.get_session(child).await.map_err(err)?;
    assert_ne!(session.status, SessionStatus::WaitingApproval);
    assert!(!session.unread);
    assert_eq!(session.pending_summary, None);
    Ok(())
}

async fn resolutions(sessions: &SessionManager, child: &str) -> Result<Vec<DecisionActor>, String> {
    let detail = sessions
        .get_session_detail(child, None)
        .await
        .map_err(err)?;
    Ok(detail
        .events
        .into_iter()
        .filter_map(|e| match e.event {
            Event::QuestionResolved { resolved_by, .. } => Some(resolved_by),
            _ => None,
        })
        .collect())
}

async fn wait_resolved(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    child: &str,
    actor: DecisionActor,
) -> Result<(), String> {
    wait_session_ev(
        rx,
        child,
        |e| matches!(e, Event::QuestionResolved { resolved_by, .. } if *resolved_by == actor),
    )
    .await?;
    Ok(())
}

async fn answer(h: &TeamHarness, parent: &str, asked: &Asked) -> Result<String, String> {
    h.coord
        .call_tool(
            parent,
            "mesh_team_decide_request",
            &json!({ "child_id": asked.child, "request_id": asked.request, "answer": "方案A" }),
        )
        .await
}

#[tokio::test]
async fn busy_parent_gets_question_steered_once_and_answers_in_same_turn() -> Result<(), String> {
    let rig = Rig::new(true, false).await?;
    let mut rx = rig.h.manager.subscribe();
    let parent = rig.working_parent(&mut rx).await?;
    let asked = ask(&rig.h, &mut rx, &parent.id, "[ask_question]").await?;
    until("插话", async || {
        rig.h
            .coord
            .question(&asked.key)
            .is_some_and(|q| q.delivered)
    })
    .await?;

    sync_parent(&rig.h.coord, &parent.id).await;
    let steered = rig.steered.lock().await.clone();
    assert_eq!(steered.len(), 1, "同一提问只插一次");
    assert!(steered[0].contains(NOTICE) && steered[0].contains(&asked.request));
    assert_user_untouched(&rig.h.manager, &asked.child).await?;

    answer(&rig.h, &parent.id, &asked).await?;
    wait_resolved(&mut rx, &asked.child, DecisionActor::ParentSession).await?;
    let detail = rig
        .h
        .manager
        .get_session_detail(&parent.id, None)
        .await
        .map_err(err)?;
    assert!(
        !detail
            .events
            .iter()
            .any(|e| matches!(e.event, Event::UserSteered { .. })),
        "系统提示不得显示成用户说的话"
    );
    assert_eq!(count_user_messages(&rig.h.manager, &parent.id).await?, 1);
    Ok(())
}

#[tokio::test]
async fn turn_ending_during_steer_wakes_parent_quietly() -> Result<(), String> {
    let rig = Rig::new(true, true).await?;
    let mut rx = rig.h.manager.subscribe();
    let parent = rig.working_parent(&mut rx).await?;
    let mut finished = rig.h.manager.subscribe();
    let asked = ask(&rig.h, &mut rx, &parent.id, "[ask_question]").await?;
    rig.steering.notified().await;
    // 第一轮是原来的工作，第二轮是被提问唤醒的静默轮。
    wait_turn_done(&mut finished, &parent.id, false).await?;
    let wake = wait_session_ev(&mut finished, &parent.id, |e| {
        matches!(e, Event::TurnFinished { .. })
    })
    .await?;
    assert!(matches!(
        wake.event,
        Event::TurnFinished {
            suppress_notify: true,
            ..
        }
    ));
    assert_eq!(rig.notices().await, 1);
    assert!(rig.steered.lock().await.is_empty());
    assert_eq!(count_system_turns(&rig.h.manager, &parent.id).await?, 1);
    assert_user_untouched(&rig.h.manager, &asked.child).await
}

#[tokio::test]
async fn clock_pauses_while_parent_waits_for_user() -> Result<(), String> {
    let rig = Rig::new(false, false).await?;
    let mut rx = rig.h.manager.subscribe();
    let parent = rig.h.create_parent("等审批", PermissionMode::Auto).await?;
    rig.h
        .manager
        .send_message(&parent.id, "[need_approval]", Vec::new(), false)
        .await
        .map_err(err)?;
    let approval = wait_session_ev(&mut rx, &parent.id, |e| {
        matches!(e, Event::ApprovalRequested { .. })
    })
    .await?;
    let Event::ApprovalRequested { request } = approval.event else {
        return Err("缺少审批".into());
    };
    let asked = ask(&rig.h, &mut rx, &parent.id, "[ask_question]").await?;
    let clock = || rig.h.coord.question(&asked.key).map(|q| q.clock);
    until("暂停", async || matches!(clock(), Some(Clock::Paused(_)))).await?;

    advance(3600).await;
    assert!(matches!(clock(), Some(Clock::Paused(_))));
    assert!(resolutions(&rig.h.manager, &asked.child).await?.is_empty());
    assert_eq!(rig.notices().await, 0, "不打断等用户的父会话");

    rig.h
        .manager
        .respond_approval(&parent.id, &request.id, ApprovalDecision::Allow, None)
        .await
        .map_err(err)?;
    until("恢复计时", async || {
        matches!(clock(), Some(Clock::Due(_)))
    })
    .await?;
    until("交给父会话", async || {
        rig.h
            .coord
            .question(&asked.key)
            .is_some_and(|q| q.delivered)
    })
    .await?;
    advance(301).await;
    wait_resolved(&mut rx, &asked.child, DecisionActor::Hub).await?;
    assert_user_untouched(&rig.h.manager, &asked.child).await
}

#[tokio::test]
async fn unanswered_question_is_answered_by_hub_exactly_once() -> Result<(), String> {
    let rig = Rig::new(false, false).await?;
    let mut rx = rig.h.manager.subscribe();
    let parent = rig.working_parent(&mut rx).await?;
    let asked = ask(&rig.h, &mut rx, &parent.id, "[ask_question]").await?;

    advance(290).await;
    assert!(matches!(
        rig.h.coord.question(&asked.key).map(|q| q.clock),
        Some(Clock::Due(_))
    ));
    assert!(resolutions(&rig.h.manager, &asked.child).await?.is_empty());
    assert_user_untouched(&rig.h.manager, &asked.child).await?;

    advance(11).await;
    wait_resolved(&mut rx, &asked.child, DecisionActor::Hub).await?;
    wait_turn_done(&mut rx, &asked.child, false).await?;
    advance(3600).await;
    sync_parent(&rig.h.coord, &parent.id).await;
    assert_eq!(
        resolutions(&rig.h.manager, &asked.child).await?,
        [DecisionActor::Hub]
    );
    assert!(answer(&rig.h, &parent.id, &asked).await.is_err());
    assert_user_untouched(&rig.h.manager, &asked.child).await
}

#[tokio::test]
async fn parent_without_steer_sees_question_on_next_tool_return() -> Result<(), String> {
    let rig = Rig::new(false, false).await?;
    let mut rx = rig.h.manager.subscribe();
    let parent = rig.working_parent(&mut rx).await?;
    let asked = ask(&rig.h, &mut rx, &parent.id, "[ask_question]").await?;

    let list = async || {
        rig.h
            .call_json(&parent.id, "mesh_team_list_children", &json!({}))
            .await
    };
    let first = list().await?;
    assert!(
        first["notice"]
            .as_str()
            .is_some_and(|n| n.contains(&asked.request))
    );
    assert!(list().await?.get("notice").is_none());
    rig.finish_parent()?;
    wait_turn_done(&mut rx, &parent.id, false).await?;
    sync_parent(&rig.h.coord, &parent.id).await;
    assert_eq!(count_system_turns(&rig.h.manager, &parent.id).await?, 0);
    Ok(())
}

#[tokio::test]
async fn user_answer_wins_over_parent_and_hub() -> Result<(), String> {
    let rig = Rig::new(false, false).await?;
    let mut rx = rig.h.manager.subscribe();
    let parent = rig.working_parent(&mut rx).await?;
    let asked = ask(&rig.h, &mut rx, &parent.id, "[ask_question]").await?;
    rig.h
        .manager
        .respond_question(&asked.child, &asked.request, "用户拍板")
        .await
        .map_err(err)?;
    wait_resolved(&mut rx, &asked.child, DecisionActor::Human).await?;
    assert!(answer(&rig.h, &parent.id, &asked).await.is_err());
    advance(3600).await;
    sync_parent(&rig.h.coord, &parent.id).await;
    assert_eq!(
        resolutions(&rig.h.manager, &asked.child).await?,
        [DecisionActor::Human]
    );
    assert_eq!(rig.notices().await, 0);
    Ok(())
}

#[tokio::test]
async fn restart_keeps_clock_without_redelivery_or_second_auto_answer() -> Result<(), String> {
    let hub = TestHub::with_drivers(
        "answer-restart",
        vec![scripted_mock_driver(Arc::new(Notify::new()))],
    )
    .await?;
    hub.set_delegated(mock_delegation_map(&["mock-fast"]))
        .await?;
    let start = async |manager: Arc<SessionManager>| -> Result<TeamHarness, String> {
        let coord = TeamCoordinator::start(Arc::clone(&manager), hub.data_dir.clone())
            .await
            .map_err(err)?;
        manager
            .set_extra_mcp_provider(coord.extra_mcp_provider())
            .await;
        Ok(TeamHarness {
            hub: TestHub {
                manager,
                store: hub.store.clone(),
                providers: hub.providers.clone(),
                data_dir: hub.data_dir.clone(),
                work_dir: hub.work_dir.clone(),
                root: hub.data_dir.join("unused"),
            },
            coord,
        })
    };
    let reboot = async || -> Result<Arc<SessionManager>, String> {
        hub.store
            .reset_busy_sessions(crate::util::now_ms(), &[])
            .await
            .map_err(err)?;
        Ok(Arc::new(SessionManager::new(
            hub.store.clone(),
            hub.providers.clone(),
            hub.data_dir.clone(),
        )))
    };

    let first = start(Arc::clone(&hub.manager)).await?;
    let mut rx = first.manager.subscribe();
    let parent = first.create_parent("父", PermissionMode::Auto).await?;
    let asked = ask(&first, &mut rx, &parent.id, "[deferred_question]").await?;
    wait_session_ev(&mut rx, &parent.id, |e| {
        matches!(
            e,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_turn_done(&mut rx, &parent.id, false).await?;
    until("记录投递", async || {
        first
            .coord
            .sessions
            .load_question_clocks()
            .await
            .is_ok_and(|v| v.is_some_and(|v| v.contains("\"delivered\":true")))
    })
    .await?;
    first.coord.shutdown();
    first.manager.shutdown_all().await;

    let second = start(reboot().await?).await?;
    let mut rx = second.manager.subscribe();
    second.coord.restore().await;
    assert!(
        second
            .coord
            .question(&asked.key)
            .is_some_and(|q| q.delivered && matches!(q.clock, Clock::Due(_)))
    );
    assert_eq!(count_system_turns(&second.manager, &parent.id).await?, 1);
    assert_user_untouched(&second.manager, &asked.child).await?;

    advance(301).await;
    wait_resolved(&mut rx, &asked.child, DecisionActor::Hub).await?;
    wait_turn_done(&mut rx, &asked.child, false).await?;
    assert_eq!(
        count_user_messages(&second.manager, &asked.child).await?,
        1,
        "代答不得冒充用户消息"
    );
    assert_user_untouched(&second.manager, &asked.child).await?;
    second.coord.shutdown();
    second.manager.shutdown_all().await;

    let third = start(reboot().await?).await?;
    third.coord.restore().await;
    advance(3600).await;
    assert_eq!(
        resolutions(&third.manager, &asked.child).await?,
        [DecisionActor::Hub]
    );
    third.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn resumed_clock_leaves_parent_time_to_relay_the_user_decision() -> Result<(), String> {
    let hub = TestHub::with_mock("answer-grace").await?;
    let coord = make_manual_coordinator(&hub).await?;
    // 发出 299 秒后父会话才去问用户。
    let key = (
        "c".to_owned(),
        "q".to_owned(),
        crate::util::now_ms() - 299_000,
    );
    coord.track_question(&key);
    coord.pause_question(&key, true).await;
    coord.pause_question(&key, false).await;
    assert!(matches!(
        coord.question(&key).map(|q| q.clock),
        Some(Clock::Due(at)) if at > tokio::time::Instant::now() + Duration::from_secs(50)
    ));
    coord.shutdown();
    hub.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn stopped_parent_is_not_woken_and_hub_answers() -> Result<(), String> {
    let rig = Rig::new(false, false).await?;
    let mut rx = rig.h.manager.subscribe();
    let parent = rig.h.create_parent("停父", PermissionMode::Auto).await?;
    rig.h
        .manager
        .send_message(&parent.id, "[ask_question]", Vec::new(), false)
        .await
        .map_err(err)?;
    wait_question_request(&mut rx, &parent.id, None).await?;
    rig.h
        .manager
        .interrupt_session(&parent.id)
        .await
        .map_err(err)?;
    wait_turn_done(&mut rx, &parent.id, true).await?;

    let asked = ask(&rig.h, &mut rx, &parent.id, "[ask_question]").await?;
    sync_parent(&rig.h.coord, &parent.id).await;
    assert_eq!(count_system_turns(&rig.h.manager, &parent.id).await?, 0);
    assert_user_untouched(&rig.h.manager, &asked.child).await?;
    advance(301).await;
    wait_resolved(&mut rx, &asked.child, DecisionActor::Hub).await?;
    Ok(())
}
