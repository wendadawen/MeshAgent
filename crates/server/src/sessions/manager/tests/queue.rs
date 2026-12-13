//! 会话出队优先级与打断搁置回归：用户输入优先于系统续跑，打断后用户排队保持且独立提醒存活。

use mesh_protocol::TurnKind;
use tokio::sync::broadcast;

use super::extra::mock_params;
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn open_session(h: &Harness) -> TestResult<(String, broadcast::Receiver<EventEnvelope>)> {
    let rx = h.manager.subscribe();
    let cwd = Some(h.dir.to_string_lossy().into_owned());
    let s = h
        .manager
        .create_session(mock_params(cwd, None, None))
        .await?;
    Ok((s.id, rx))
}

async fn start_blocked(
    m: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    system: bool,
) -> TestResult {
    if system {
        assert!(!m.send_system_message(sid, "block".into()).await?);
    } else {
        m.send_message(sid, "block", Vec::new(), false).await?;
    }
    wait_event(rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    Ok(())
}

async fn queue_user(m: &SessionManager, sid: &str, text: &str, steer: bool) -> TestResult<String> {
    let (queued, id) = m.send_message(sid, text, Vec::new(), steer).await?;
    assert!(queued);
    Ok(id.ok_or("缺少排队 ID")?)
}

async fn collect_turns(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    need_interrupt: bool,
    ok_turns: usize,
) -> TestResult<Vec<TurnKind>> {
    let (mut kinds, mut saw_interrupt, mut done) = (Vec::new(), !need_interrupt, 0);
    wait_event(rx, |event| {
        if let Event::TurnStarted { kind, .. } = event {
            kinds.push(*kind);
        }
        if matches!(
            event,
            Event::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        ) {
            saw_interrupt = true;
        }
        if saw_interrupt && matches!(event, Event::TurnFinished { ok: true, .. }) {
            done += 1;
        }
        saw_interrupt && done == ok_turns
    })
    .await?;
    Ok(kinds)
}

async fn assert_state(
    m: &SessionManager,
    sid: &str,
    status: Option<SessionStatus>,
    expected_queue: &[&str],
) -> TestResult {
    let detail = m.get_session_detail(sid, None, None).await?;
    if let Some(expected) = status {
        assert_eq!(detail.session.status, expected);
    }
    let texts: Vec<_> = detail.queue.iter().map(|q| q.text.as_str()).collect();
    assert_eq!(texts, expected_queue);
    Ok(())
}

#[tokio::test]
async fn user_queue_drains_before_system_queue() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    // 常规轮次阻塞期间同时积压系统提醒与用户排队，结束后先清完用户排队再跑系统提醒。
    start_blocked(m, &mut rx, &sid, false).await?;
    assert!(m.send_system_message(&sid, "sys-1".into()).await?);
    queue_user(m, &sid, "user-1", false).await?;
    assert!(m.send_system_message(&sid, "sys-2".into()).await?);
    queue_user(m, &sid, "user-2", false).await?;
    assert_state(m, &sid, None, &["user-1", "user-2"]).await?;

    m.respond_approval(&sid, "ap-1", ApprovalDecision::Allow)
        .await?;
    let kinds = collect_turns(&mut rx, false, 5).await?;
    assert_eq!(
        *h.log.lock().await,
        ["block", "user-1", "user-2", "sys-1", "sys-2"]
    );
    assert_eq!(
        kinds,
        [
            TurnKind::Chat,
            TurnKind::Chat,
            TurnKind::System,
            TurnKind::System
        ]
    );

    // 系统轮次运行期间又有用户排队和新的系统提醒，结束后同样先执行用户输入。
    start_blocked(m, &mut rx, &sid, true).await?;
    assert!(m.send_system_message(&sid, "sys-after".into()).await?);
    queue_user(m, &sid, "user-urgent", true).await?;
    m.respond_approval(&sid, "ap-1", ApprovalDecision::Allow)
        .await?;
    let kinds = collect_turns(&mut rx, false, 3).await?;
    assert_eq!(
        *h.log.lock().await,
        [
            "block",
            "user-1",
            "user-2",
            "sys-1",
            "sys-2",
            "block",
            "user-urgent",
            "sys-after"
        ]
    );
    assert_eq!(kinds, [TurnKind::Chat, TurnKind::System]);
    assert_state(m, &sid, Some(SessionStatus::Idle), &[]).await?;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}

#[tokio::test]
async fn interrupt_keeps_user_queue_held_while_system_reminders_survive() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    start_blocked(m, &mut rx, &sid, false).await?;
    let held_id = queue_user(m, &sid, "user-held", false).await?;
    assert!(m.send_system_message(&sid, "timer-queued".into()).await?);

    m.interrupt_session(&sid).await?;
    assert_eq!(collect_turns(&mut rx, true, 1).await?, [TurnKind::System]);
    assert_eq!(h.interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(*h.log.lock().await, ["block", "timer-queued"]);
    assert_state(m, &sid, Some(SessionStatus::Idle), &["user-held"]).await?;

    // 打断空闲后又到达新的独立定时器/命令提醒：仍应执行，且不能顺带拉起被搁置的用户排队。
    assert!(
        !m.send_system_message(&sid, "timer-after-stop".into())
            .await?
    );
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::System]);
    assert_eq!(
        *h.log.lock().await,
        ["block", "timer-queued", "timer-after-stop"]
    );
    assert_state(m, &sid, Some(SessionStatus::Idle), &["user-held"]).await?;

    // 用户手动立即发送被搁置的排队消息后，应以普通对话轮次正常执行并清空队列。
    m.promote_queued_message(&sid, &held_id).await?;
    assert_eq!(collect_turns(&mut rx, false, 1).await?, [TurnKind::Chat]);
    assert_eq!(
        *h.log.lock().await,
        ["block", "timer-queued", "timer-after-stop", "user-held"]
    );
    assert_state(m, &sid, Some(SessionStatus::Idle), &[]).await?;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}

#[tokio::test]
async fn promote_queued_while_busy_interrupts_and_runs_immediately() -> TestResult {
    let h = harness().await?;
    let (m, (sid, mut rx)) = (&h.manager, open_session(&h).await?);

    start_blocked(m, &mut rx, &sid, false).await?;
    let first_id = queue_user(m, &sid, "urgent-now", false).await?;
    let _second_id = queue_user(m, &sid, "follow-up", false).await?;
    assert_state(m, &sid, None, &["urgent-now", "follow-up"]).await?;

    // 忙态立即发送队首消息：先打断当前阻塞轮次，收尾后立刻执行该消息，再顺序续跑后续排队。
    m.promote_queued_message(&sid, &first_id).await?;
    assert_eq!(
        collect_turns(&mut rx, true, 2).await?,
        [TurnKind::Chat, TurnKind::Chat]
    );
    assert_eq!(h.interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(*h.log.lock().await, ["block", "urgent-now", "follow-up"]);
    assert_state(m, &sid, Some(SessionStatus::Idle), &[]).await?;
    let _ = tokio::fs::remove_dir_all(&h.dir).await;
    Ok(())
}
