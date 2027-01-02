//! 上游临时故障自动继续：假驱动按脚本失败，虚拟时钟推进等待时间。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mesh_protocol::{
    CollabTurnStatus, ErrorCode, ErrorPayload, Event, EventEnvelope, PermissionMode, ProviderKind,
    SessionStatus,
};
use mesh_providers::DriverEvent;
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use super::resume::CONTINUE_PROMPT;
use super::test_support::events::{wait_session_event, wait_turn_finished};
use super::test_support::fake_driver::{FakeDriver, FakeDriverConfig};
use super::test_support::{TestHub, TestResult, mock_delegation_map};
use crate::workspace::BackgroundTaskManager;

const BUSY: &str = "API Error: 号池负载过高，稍后再试";
const REFUSED: &str =
    "Anthropic refused this request under its usage policy. Do not retry this request.";

#[derive(Clone, Copy)]
enum Step {
    Ok,
    Fail(&'static str),
    /// 先吐出一段正文再失败。
    Partial(&'static str),
    /// 不结束本轮，由测试稍后注入结果。
    Hold,
}

type Script = Arc<Mutex<VecDeque<Step>>>;
type Held = mpsc::UnboundedSender<DriverEvent>;

struct Rig {
    hub: TestHub,
    bg: Arc<BackgroundTaskManager>,
    rx: broadcast::Receiver<EventEnvelope>,
    log: Arc<tokio::sync::Mutex<Vec<String>>>,
    held: mpsc::UnboundedReceiver<Held>,
    sid: String,
}

fn failure(detail: &str) -> DriverEvent {
    DriverEvent::TurnFinished {
        ok: false,
        interrupted: false,
        error: Some(ErrorPayload::new(ErrorCode::TurnFailed, detail)),
        usage: None,
    }
}

fn bind(hub: &TestHub) -> Arc<BackgroundTaskManager> {
    let bg = BackgroundTaskManager::new(broadcast::channel(64).0, hub.data_dir.clone());
    hub.manager.bind_background_tasks(&bg);
    bg
}

async fn rig(steps: &[Step]) -> TestResult<Rig> {
    let script: Script = Arc::new(Mutex::new(steps.iter().copied().collect()));
    let (slot, held) = mpsc::unbounded_channel();
    let cfg = FakeDriverConfig {
        models: vec!["mock-a".into(), "mock-b".into()],
        turn_hook: Some(Arc::new(move |ctx| {
            let step = script.lock().ok().and_then(|mut s| s.pop_front());
            match step.unwrap_or(Step::Ok) {
                Step::Ok => ctx.finish(true),
                Step::Fail(detail) => ctx.emit(failure(detail)),
                Step::Partial(detail) => {
                    ctx.emit(DriverEvent::TextDelta {
                        text: "已改好一半".into(),
                    });
                    ctx.emit(failure(detail));
                }
                Step::Hold => {
                    if let Some(tx) = ctx.clone_tx() {
                        let _ = slot.send(tx);
                    }
                }
            }
            Ok(true)
        })),
        ..FakeDriverConfig::new(ProviderKind::Mock)
    };
    let log = Arc::clone(&cfg.log);
    let hub = TestHub::with_drivers("resume", vec![Arc::new(FakeDriver::from_config(cfg))]).await?;
    let sid = hub
        .create_session(
            ProviderKind::Mock,
            Some("mock-a"),
            None,
            Some(PermissionMode::Auto),
        )
        .await?
        .id;
    let bg = bind(&hub);
    let rx = hub.manager.subscribe();
    Ok(Rig {
        hub,
        bg,
        rx,
        log,
        held,
        sid,
    })
}

/// 虚拟时钟前进后立刻恢复，避免事件等待的超时跟着快进。
async fn elapse(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    tokio::time::resume();
}

impl Rig {
    async fn send(&self, text: &str) -> TestResult<(bool, Option<String>)> {
        Ok(self
            .hub
            .manager
            .send_message(&self.sid, text, vec![], false)
            .await?)
    }

    /// 等到指定会话进入等待（`true`）或开始继续（`false`），返回轮次编号。
    async fn auto_continue(&mut self, sid: &str, waiting: bool) -> TestResult<String> {
        let env = wait_session_event(&mut self.rx, sid, |ev| {
            assert!(
                !matches!(ev, Event::TurnFinished { .. }),
                "自动继续期间不得收尾：{ev:?}"
            );
            matches!(ev, Event::AutoContinue { resume_at, .. } if resume_at.is_some() == waiting)
        })
        .await?;
        match env.event {
            Event::AutoContinue { turn_id, .. } => Ok(turn_id),
            other => Err(format!("意外事件 {other:?}").into()),
        }
    }

    async fn finished(&mut self, sid: &str) -> TestResult<(String, bool, bool)> {
        match wait_turn_finished(&mut self.rx, sid, None).await?.event {
            Event::TurnFinished {
                turn_id,
                ok,
                interrupted,
                ..
            } => Ok((turn_id, ok, interrupted)),
            other => Err(format!("意外事件 {other:?}").into()),
        }
    }

    /// 等到下一个挂起的投递，返回注入结果用的通道。
    async fn held_turn(&mut self) -> TestResult<Held> {
        Ok(
            tokio::time::timeout(Duration::from_secs(6), self.held.recv())
                .await?
                .ok_or("通道已关闭")?,
        )
    }

    async fn sent(&self) -> Vec<String> {
        self.log.lock().await.clone()
    }

    async fn status(&self) -> TestResult<SessionStatus> {
        Ok(self.hub.manager.get_session(&self.sid).await?.status)
    }

    /// 没有定时记录即不会再投递。
    async fn no_pending_resume(&self) -> bool {
        self.bg.stored_resumes().await.is_empty()
    }

    async fn restart(&mut self) -> TestResult {
        self.hub.manager.shutdown_all().await;
        self.bg.shutdown().await;
        self.hub.restart_manager().await;
        self.bg = bind(&self.hub);
        self.rx = self.hub.manager.subscribe();
        self.hub
            .manager
            .recover_busy_sessions(crate::util::now_ms())
            .await?;
        let ids: Vec<String> = self
            .hub
            .store
            .list_sessions(false)
            .await?
            .into_iter()
            .map(|s| s.id)
            .collect();
        self.bg.restore(&ids).await;
        Ok(())
    }
}

#[tokio::test]
async fn backs_off_in_same_turn_and_success_resets_count() -> TestResult {
    let mut t = rig(&[
        Step::Fail(BUSY),
        Step::Fail(BUSY),
        Step::Fail(BUSY),
        Step::Ok,
        Step::Fail(BUSY),
    ])
    .await?;
    let sid = t.sid.clone();
    t.send("做任务").await?;
    let turn = t.auto_continue(&sid, true).await?;
    for delay in [10, 30, 60] {
        assert_eq!(t.status().await?, SessionStatus::Running);
        assert!(t.bg.list(&sid).await.is_empty(), "不进任务列表");
        elapse(delay - 1).await;
        assert!(!t.no_pending_resume().await, "未到点不得继续");
        elapse(1).await;
        assert_eq!(t.auto_continue(&sid, false).await?, turn);
        if delay != 60 {
            assert_eq!(t.auto_continue(&sid, true).await?, turn);
        }
    }
    assert_eq!(t.finished(&sid).await?, (turn, true, false));
    // 没有任何输出时每次都重新处理原消息。
    assert_eq!(t.sent().await, ["做任务"; 4]);

    t.send("下一件").await?;
    t.auto_continue(&sid, true).await?;
    elapse(10).await;
    t.auto_continue(&sid, false).await?;
    assert!(t.finished(&sid).await?.1);
    Ok(())
}

#[tokio::test]
async fn partial_output_continues_instead_of_repeating() -> TestResult {
    let mut t = rig(&[Step::Partial(BUSY)]).await?;
    let sid = t.sid.clone();
    t.send("改文件").await?;
    t.auto_continue(&sid, true).await?;
    elapse(10).await;
    t.auto_continue(&sid, false).await?;
    assert!(t.finished(&sid).await?.1);
    assert_eq!(t.sent().await, ["改文件", CONTINUE_PROMPT]);
    Ok(())
}

#[tokio::test]
async fn reports_failure_after_five_retries_and_holds_queue() -> TestResult {
    let mut steps = vec![Step::Hold];
    steps.extend([Step::Fail(BUSY); 5]);
    let mut t = rig(&steps).await?;
    let sid = t.sid.clone();
    t.send("做任务").await?;
    assert!(t.send("排队的").await?.0);
    let tx = t.held_turn().await?;
    tx.send(failure(BUSY))?;
    for delay in [10, 30, 60, 180, 300] {
        t.auto_continue(&sid, true).await?;
        elapse(delay).await;
        t.auto_continue(&sid, false).await?;
    }
    let (_, ok, interrupted) = t.finished(&sid).await?;
    assert!(!ok && !interrupted);
    assert_eq!(t.status().await?, SessionStatus::Error);
    assert!(t.no_pending_resume().await);
    assert_eq!(t.sent().await, ["做任务"; 6]);
    let detail = t.hub.manager.get_session_detail(&sid, None).await?;
    assert!(detail.queue_held && detail.queue.len() == 1);
    Ok(())
}

#[tokio::test]
async fn refusal_is_never_retried() -> TestResult {
    let mut t = rig(&[Step::Fail(REFUSED)]).await?;
    let sid = t.sid.clone();
    t.send("做任务").await?;
    let env = wait_session_event(&mut t.rx, &sid, |ev| {
        assert!(!matches!(ev, Event::AutoContinue { .. }));
        matches!(ev, Event::TurnFinished { ok: false, .. })
    })
    .await?;
    assert!(matches!(env.event, Event::TurnFinished { .. }));
    assert!(t.no_pending_resume().await);
    assert_eq!(t.status().await?, SessionStatus::Error);
    Ok(())
}

#[tokio::test]
async fn message_during_wait_takes_over_behind_the_queue() -> TestResult {
    let mut t = rig(&[Step::Hold, Step::Hold]).await?;
    let sid = t.sid.clone();
    t.send("原任务").await?;
    t.send("先排队").await?;
    let tx = t.held_turn().await?;
    tx.send(failure(BUSY))?;
    t.auto_continue(&sid, true).await?;

    assert!(t.send("后来的").await?.0, "排在已有消息之后");
    let (_, ok, interrupted) = t.finished(&sid).await?;
    assert!(!ok && interrupted);
    assert!(t.no_pending_resume().await);
    let tx = t.held_turn().await?;
    tx.send(DriverEvent::TurnFinished {
        ok: true,
        interrupted: false,
        error: None,
        usage: None,
    })?;
    assert!(t.finished(&sid).await?.1);
    assert!(t.finished(&sid).await?.1);
    assert_eq!(t.sent().await, ["原任务", "先排队", "后来的"]);
    Ok(())
}

#[tokio::test]
async fn stop_switch_and_archive_cancel_the_wait() -> TestResult {
    for action in ["stop", "model", "archive"] {
        let mut t = rig(&[Step::Fail(BUSY)]).await?;
        let sid = t.sid.clone();
        t.send("做任务").await?;
        let turn = t.auto_continue(&sid, true).await?;
        match action {
            "stop" => t.hub.manager.interrupt_session(&sid).await?,
            "model" => {
                t.hub
                    .manager
                    .set_model(&sid, "mock-b", None, None, None, None)
                    .await?;
            }
            _ => {
                t.hub.manager.archive_session(&sid, true).await?;
                t.bg.stop_for_session(&sid).await;
            }
        }
        assert_eq!(t.finished(&sid).await?, (turn, false, true), "{action}");
        assert!(t.no_pending_resume().await, "{action}");
        assert_eq!(t.status().await?, SessionStatus::Idle, "{action}");
        assert_eq!(t.sent().await.len(), 1, "{action}");
    }
    Ok(())
}

#[tokio::test]
async fn stop_keeps_queue_held_and_promote_sends_it() -> TestResult {
    for promote in [false, true] {
        let mut t = rig(&[Step::Hold]).await?;
        let sid = t.sid.clone();
        t.send("原任务").await?;
        let queued = t.send("排队的").await?.1.ok_or("应排队")?;
        t.held_turn().await?.send(failure(BUSY))?;
        t.auto_continue(&sid, true).await?;
        if promote {
            t.hub.manager.promote_queued_message(&sid, &queued).await?;
        } else {
            t.hub.manager.interrupt_session(&sid).await?;
        }
        assert!(t.finished(&sid).await?.2);
        assert!(t.no_pending_resume().await);
        if promote {
            assert!(t.finished(&sid).await?.1);
            assert_eq!(t.sent().await, ["原任务", "排队的"]);
        } else {
            let detail = t.hub.manager.get_session_detail(&sid, None).await?;
            assert!(detail.queue_held && detail.queue.len() == 1);
            assert_eq!(t.sent().await, ["原任务"]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn resume_now_runs_once() -> TestResult {
    let mut t = rig(&[Step::Fail(BUSY)]).await?;
    let sid = t.sid.clone();
    t.send("做任务").await?;
    t.auto_continue(&sid, true).await?;
    t.hub.manager.resume_queue(&sid).await?;
    t.auto_continue(&sid, false).await?;
    assert!(t.finished(&sid).await?.1);
    assert!(t.no_pending_resume().await);
    assert_eq!(t.sent().await.len(), 2);
    Ok(())
}

#[tokio::test]
async fn restart_keeps_the_wait_and_runs_once() -> TestResult {
    let mut t = rig(&[Step::Fail(BUSY)]).await?;
    let sid = t.sid.clone();
    t.send("做任务").await?;
    let turn = t.auto_continue(&sid, true).await?;
    t.restart().await?;
    assert_eq!(t.status().await?, SessionStatus::Running);
    elapse(11).await;
    assert_eq!(t.auto_continue(&sid, false).await?, turn);
    assert_eq!(t.finished(&sid).await?, (turn, true, false));
    // 重启后原消息从事件里取回。
    assert_eq!(t.sent().await, ["做任务", "做任务"]);
    assert!(t.no_pending_resume().await);

    t.restart().await?;
    assert_eq!(t.status().await?, SessionStatus::Idle);
    assert_eq!(t.sent().await.len(), 2);
    Ok(())
}

#[tokio::test]
async fn parent_receives_failure_only_after_last_retry() -> TestResult {
    let mut t = rig(&[Step::Fail(BUSY); 6]).await?;
    let pid = t.sid.clone();
    t.hub
        .set_delegated(mock_delegation_map(&["mock-a"]))
        .await?;
    let cid = t
        .hub
        .create_child(&pid, "子", "mock-a", PermissionMode::Auto)
        .await?
        .id;
    t.hub
        .manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "查问题")
        .await?;
    for delay in [10, 30, 60, 180, 300] {
        t.auto_continue(&cid, true).await?;
        let turns = t.hub.manager.list_collab_turns(&pid, None, false).await?;
        assert_eq!(turns[0].status, CollabTurnStatus::Running);
        elapse(delay).await;
        t.auto_continue(&cid, false).await?;
    }
    assert!(!t.finished(&cid).await?.1);
    let unhandled = t.hub.manager.list_collab_turns(&pid, None, true).await?;
    assert_eq!(unhandled.len(), 1);
    assert_eq!(unhandled[0].status, CollabTurnStatus::Error);
    Ok(())
}

#[tokio::test]
async fn parent_receives_one_result_after_child_recovers() -> TestResult {
    for restart in [false, true] {
        let mut t = rig(&[Step::Fail(BUSY), Step::Fail(BUSY)]).await?;
        let pid = t.sid.clone();
        t.hub
            .set_delegated(mock_delegation_map(&["mock-a"]))
            .await?;
        let cid = t
            .hub
            .create_child(&pid, "子", "mock-a", PermissionMode::Auto)
            .await?
            .id;
        t.hub
            .manager
            .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "查问题")
            .await?;
        t.auto_continue(&cid, true).await?;
        if restart {
            t.restart().await?;
        }
        for delay in [10, 30] {
            let turns = t.hub.manager.list_collab_turns(&pid, None, false).await?;
            assert_eq!(turns.len(), 1);
            assert_eq!(turns[0].status, CollabTurnStatus::Running);
            assert!(
                t.hub
                    .manager
                    .try_collab_continue_batch(&pid, |_| ("wake".into(), vec![]))
                    .await?
                    .is_empty()
            );
            elapse(delay + 1).await;
            t.auto_continue(&cid, false).await?;
            if delay == 10 {
                t.auto_continue(&cid, true).await?;
            }
        }
        assert!(t.finished(&cid).await?.1);
        let unhandled = t.hub.manager.list_collab_turns(&pid, None, true).await?;
        assert_eq!(unhandled.len(), 1, "restart={restart}");
        assert_eq!(unhandled[0].status, CollabTurnStatus::Done);
    }
    Ok(())
}
