//! 按用户文本标记推进一轮模拟事件。

use std::sync::atomic::Ordering;

use mesh_protocol::{ApprovalDecision, PermissionMode, QuestionOption, TurnUsage};
use tokio::sync::oneshot;

use super::{CONTEXT_LIMIT, Outcome, SLOW_TURN_BOUND, Shared, TURN_OVERHEAD, TurnCtrl};
use crate::traits::DriverEvent;

pub(super) async fn perform(shared: &Shared, ctrl: &TurnCtrl, text: &str) -> Outcome {
    if ctrl.cancel.load(Ordering::SeqCst) {
        return Outcome::Interrupted;
    }
    if text.contains("[mcps]") {
        let names = shared
            .mcp_servers
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let marker = marker(shared).await;
        return if send(
            shared,
            DriverEvent::TextDelta {
                text: format!("{marker}mcps={names}"),
            },
        ) {
            Outcome::Done(None)
        } else {
            Outcome::Closed
        };
    }
    if text.contains("[slow]") {
        return slow_turn(shared, ctrl, text).await;
    }
    if text.contains("[ask_question]") {
        return question_turn(shared, ctrl).await;
    }
    let permission = *shared.permission.lock().await;
    if text.contains("[need_approval")
        || (permission == PermissionMode::Ask && text.contains("[tool]"))
    {
        return approval_turn(shared, ctrl, text).await;
    }
    normal_turn(shared, text).await
}

async fn slow_turn(shared: &Shared, ctrl: &TurnCtrl, text: &str) -> Outcome {
    let marker = marker(shared).await;
    if !send(
        shared,
        DriverEvent::ThinkingDelta {
            text: "正在思考".into(),
        },
    ) {
        return Outcome::Closed;
    }
    if !send(
        shared,
        DriverEvent::TextDelta {
            text: format!("{marker}{text}"),
        },
    ) {
        return Outcome::Closed;
    }
    tokio::select! {
        biased;
        _ = until_cancelled(ctrl) => Outcome::Interrupted,
        _ = tokio::time::sleep(SLOW_TURN_BOUND) => Outcome::Done(None),
    }
}

async fn question_turn(shared: &Shared, ctrl: &TurnCtrl) -> Outcome {
    let (tx, rx) = oneshot::channel();
    let question_id = format!("q-{}", uuid::Uuid::new_v4());
    *shared.question.lock().await = Some((question_id.clone(), tx));
    let requested = DriverEvent::QuestionRequested {
        question_id,
        items: vec![mesh_protocol::QuestionItem {
            id: "q-0".into(),
            prompt: "请选择继续方式？".into(),
            options: vec![
                QuestionOption {
                    id: "a".into(),
                    label: "方案A".into(),
                },
                QuestionOption {
                    id: "b".into(),
                    label: "方案B".into(),
                },
            ],
            multi_select: false,
        }],
        deferred: false,
    };
    if !send(shared, requested) {
        return Outcome::Closed;
    }
    match wait_oneshot(ctrl, rx).await {
        None => Outcome::Interrupted,
        Some(answer) => {
            let marker = marker(shared).await;
            if send(
                shared,
                DriverEvent::TextDelta {
                    text: format!("{marker}已收到回答：{answer}"),
                },
            ) {
                Outcome::Done(None)
            } else {
                Outcome::Closed
            }
        }
    }
}

async fn approval_turn(shared: &Shared, ctrl: &TurnCtrl, text: &str) -> Outcome {
    let (tx, rx) = oneshot::channel();
    let approval_id = format!("appr-{}", uuid::Uuid::new_v4());
    let summary = summarize(text);
    *shared.approval.lock().await = Some((approval_id.clone(), tx));
    let tool_name = extract_approval_tool_name(text).unwrap_or_else(|| "shell".into());
    let requested = DriverEvent::ApprovalRequested {
        approval_id,
        tool_name,
        summary: summary.clone(),
        detail: Some(text.to_string()),
    };
    if !send(shared, requested) {
        return Outcome::Closed;
    }
    match wait_oneshot(ctrl, rx).await {
        None => Outcome::Interrupted,
        Some(ApprovalDecision::Deny) => {
            let marker = marker(shared).await;
            if send(
                shared,
                DriverEvent::TextDelta {
                    text: format!("{marker}已拒绝"),
                },
            ) {
                Outcome::Done(None)
            } else {
                Outcome::Closed
            }
        }
        Some(ApprovalDecision::Allow) => {
            let marker = marker(shared).await;
            let call_id = "mock-shell".to_string();
            let steps = [
                DriverEvent::ToolStarted {
                    call_id: call_id.clone(),
                    name: "shell".into(),
                    input_summary: summary,
                },
                DriverEvent::ToolFinished {
                    call_id,
                    ok: true,
                    output_summary: "已允许".into(),
                    input_summary: None,
                },
                DriverEvent::TextDelta {
                    text: format!("{marker}已允许"),
                },
            ];
            for event in steps {
                if !send(shared, event) {
                    return Outcome::Closed;
                }
            }
            Outcome::Done(None)
        }
    }
}

async fn normal_turn(shared: &Shared, text: &str) -> Outcome {
    let marker = marker(shared).await;
    if !send(
        shared,
        DriverEvent::ThinkingDelta {
            text: "正在思考".into(),
        },
    ) {
        return Outcome::Closed;
    }
    for part in text_parts(&marker, text) {
        if !send(shared, DriverEvent::TextDelta { text: part }) {
            return Outcome::Closed;
        }
    }
    let summary = truncate(text, 80);
    let tools = [
        DriverEvent::ToolStarted {
            call_id: "mock-echo".into(),
            name: "echo".into(),
            input_summary: summary,
        },
        DriverEvent::ToolFinished {
            call_id: "mock-echo".into(),
            ok: true,
            output_summary: "完成".into(),
            input_summary: None,
        },
    ];
    for event in tools {
        if !send(shared, event) {
            return Outcome::Closed;
        }
    }
    let used = charge(shared, text).await;
    let usage = TurnUsage {
        input_tokens: text.chars().count() as u64 + 32,
        output_tokens: 32,
        total_tokens: text.chars().count() as u64 + TURN_OVERHEAD,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        inferences: None,
    };
    if send(
        shared,
        DriverEvent::ContextUpdated {
            used,
            limit: Some(200_000),
        },
    ) {
        Outcome::Done(Some(usage))
    } else {
        Outcome::Closed
    }
}

async fn marker(shared: &Shared) -> String {
    let model = shared.model.lock().await.clone();
    format!("[model={model}] [ext={}] ", shared.external_id)
}

async fn charge(shared: &Shared, text: &str) -> u64 {
    let mut used = shared.used.lock().await;
    let add = (text.chars().count() as u64).saturating_add(TURN_OVERHEAD);
    *used = used.saturating_add(add).min(CONTEXT_LIMIT);
    *used
}

fn send(shared: &Shared, event: DriverEvent) -> bool {
    shared.events.send(event).is_ok()
}

fn text_parts(marker: &str, text: &str) -> Vec<String> {
    let mut parts = vec![marker.to_string()];
    if text.is_empty() {
        return parts;
    }
    let count = text.chars().count();
    let mid = count / 2;
    let mut first = String::new();
    let mut second = String::new();
    for (index, ch) in text.chars().enumerate() {
        if mid == 0 || index < mid {
            first.push(ch);
        } else {
            second.push(ch);
        }
    }
    parts.push(first);
    if !second.is_empty() {
        parts.push(second);
    }
    parts
}

fn summarize(text: &str) -> String {
    format!("请求执行 shell：{}", truncate(text, 80))
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

async fn wait_oneshot<T>(ctrl: &TurnCtrl, mut rx: oneshot::Receiver<T>) -> Option<T> {
    loop {
        if ctrl.cancel.load(Ordering::SeqCst) {
            return None;
        }
        let notified = ctrl.notify.notified();
        tokio::pin!(notified);
        if ctrl.cancel.load(Ordering::SeqCst) {
            return None;
        }
        tokio::select! {
            biased;
            _ = &mut notified => {
                if ctrl.cancel.load(Ordering::SeqCst) {
                    return None;
                }
            }
            val = &mut rx => return val.ok(),
        }
    }
}

async fn until_cancelled(ctrl: &TurnCtrl) {
    loop {
        if ctrl.cancel.load(Ordering::SeqCst) {
            return;
        }
        let notified = ctrl.notify.notified();
        tokio::pin!(notified);
        if ctrl.cancel.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

fn extract_approval_tool_name(text: &str) -> Option<String> {
    let prefix = "[need_approval:";
    let start = text.find(prefix)? + prefix.len();
    let end = text[start..].find(']')?;
    let name = text[start..start + end].trim();
    (!name.is_empty()).then(|| name.to_owned())
}
