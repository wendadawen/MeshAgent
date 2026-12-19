//! `sessions/` 与 `team/` 共享测试事件等待与通用查询 helper（统一跳过 `RecvError::Lagged`）。

use std::time::Duration;

use mesh_protocol::{Event, EventEnvelope, QuestionRequest, TurnKind};
use tokio::sync::broadcast;

use crate::sessions::{PendingCollabTurn, SessionManager};

/// 在超时窗口内等待匹配谓词的广播事件，自动跳过 `RecvError::Lagged`。
pub(crate) async fn wait_event(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    mut pred: impl FnMut(&EventEnvelope) -> bool,
) -> Result<EventEnvelope, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err("等待事件超时".into());
        }
        match tokio::time::timeout(remain, rx.recv()).await {
            Ok(Ok(env)) if pred(&env) => return Ok(env),
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(err)) => return Err(format!("事件通道关闭: {err}")),
            Err(_) => return Err("等待事件超时".into()),
        }
    }
}

/// 等待指定会话的匹配事件。
pub(crate) async fn wait_session_event(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    mut pred: impl FnMut(&Event) -> bool,
) -> Result<EventEnvelope, String> {
    wait_event(rx, |env| {
        env.session_id.as_deref() == Some(sid) && pred(&env.event)
    })
    .await
}

/// 等待指定会话的回合结束（可选匹配 `turn_id`）。
pub(crate) async fn wait_turn_finished(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    turn_id: Option<&str>,
) -> Result<EventEnvelope, String> {
    wait_session_event(rx, sid, |ev| {
        matches!(ev, Event::TurnFinished { turn_id: tid, .. } if turn_id.is_none_or(|want| tid == want))
    })
    .await
}

/// 等待指定会话的指定 `turn_id` 回合以 `ok: true` 结束。
pub(crate) async fn wait_turn_ok(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    turn_id: &str,
) -> Result<EventEnvelope, String> {
    wait_session_event(
        rx,
        sid,
        |ev| matches!(ev, Event::TurnFinished { turn_id: tid, ok: true, .. } if tid == turn_id),
    )
    .await
}

/// 等待指定会话按给定成功/打断结果结束回合。
pub(crate) async fn wait_turn_done(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    interrupted: bool,
) -> Result<EventEnvelope, String> {
    wait_session_event(rx, sid, |ev| {
        matches!(
            ev,
            Event::TurnFinished {
                ok,
                interrupted: got,
                ..
            } if *got == interrupted && (interrupted || *ok)
        )
    })
    .await
}

/// 等待指定会话发出提问请求（可选过滤 `awaiting_parent`）。
pub(crate) async fn wait_question_request(
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    awaiting_parent: Option<bool>,
) -> Result<QuestionRequest, String> {
    let env = wait_session_event(rx, sid, |ev| {
        matches!(
            ev,
            Event::QuestionRequested { request }
                if awaiting_parent.is_none_or(|want| request.awaiting_parent == want)
        )
    })
    .await?;
    match env.event {
        Event::QuestionRequested { request } => Ok(request),
        _ => Err("预期 QuestionRequested".into()),
    }
}

/// 发送触发审批阻塞的消息并等待进入 `ApprovalRequested`。
pub(crate) async fn start_blocked(
    manager: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    text: &str,
) -> Result<(), String> {
    manager
        .send_message(sid, text, Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_event(rx, sid, |ev| matches!(ev, Event::ApprovalRequested { .. })).await?;
    Ok(())
}

/// 构造确定性的批量续跑提示词与对应 turn_id 清单。
pub(crate) fn batch_prompt(tag: &str, items: &[PendingCollabTurn]) -> (String, Vec<String>) {
    let ids: Vec<String> = items.iter().map(|i| i.turn.turn_id.clone()).collect();
    (format!("{tag}-{}:{}", ids.len(), ids.join(",")), ids)
}

/// 统计会话历史中的系统回合数量。
pub(crate) async fn count_system_turns(
    sessions: &SessionManager,
    sid: &str,
) -> Result<usize, String> {
    let detail = sessions
        .get_session_detail(sid, Some(400))
        .await
        .map_err(|e| e.to_string())?;
    Ok(detail
        .events
        .iter()
        .filter(|env| {
            matches!(
                env.event,
                Event::TurnStarted {
                    kind: TurnKind::System,
                    ..
                }
            )
        })
        .count())
}

/// 发送同步屏障消息等待执行完毕后再统计会话的系统回合数量。
pub(crate) async fn count_system_turns_with_barrier(
    sessions: &SessionManager,
    rx: &mut broadcast::Receiver<EventEnvelope>,
    sid: &str,
    barrier: &str,
) -> Result<usize, String> {
    sessions
        .send_message(sid, barrier, Vec::new(), false)
        .await
        .map_err(|e| e.to_string())?;
    wait_session_event(
        rx,
        sid,
        |ev| matches!(ev, Event::TextDelta { text } if text.contains(barrier)),
    )
    .await?;
    wait_turn_done(rx, sid, false).await?;
    count_system_turns(sessions, sid).await
}

/// 统计会话历史中的 `UserMessage` 数量。
pub(crate) async fn count_user_messages(
    sessions: &SessionManager,
    sid: &str,
) -> Result<usize, String> {
    let detail = sessions
        .get_session_detail(sid, Some(400))
        .await
        .map_err(|e| e.to_string())?;
    Ok(detail
        .events
        .iter()
        .filter(|env| matches!(env.event, Event::UserMessage { .. }))
        .count())
}
