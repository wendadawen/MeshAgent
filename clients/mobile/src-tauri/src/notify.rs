//! 移动端原生系统通知引擎：直接消费 `HubPool` 实时事件并触发系统通知，不经过 WebView JS，
//! 彻底解决 Android/iOS 应用切到后台后 WebView 冻结导致漏通知或延迟补弹的问题。

use std::collections::HashMap;
use std::sync::Mutex;

use mesh_protocol::{Event, EventEnvelope, Reply};
use serde::Deserialize;
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

/// 与前端 `NotifySyncPrefs` 对齐的通知偏好开关。
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyPrefs {
    pub done: bool,
    pub failed: bool,
    pub approval: bool,
}

impl Default for NotifyPrefs {
    fn default() -> Self {
        Self {
            done: true,
            failed: true,
            approval: true,
        }
    }
}

/// 移动端原生通知状态（轻量缓存会话标题与已通知序号，纯内存、零额外 RPC）。
#[derive(Default)]
pub struct MobileNotifier {
    prefs: Mutex<NotifyPrefs>,
    titles: Mutex<HashMap<(String, String), String>>,
    last_notified_seq: Mutex<HashMap<String, u64>>,
}

impl MobileNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// 同步前端通知开关。
    pub fn set_prefs(&self, prefs: NotifyPrefs) {
        if let Ok(mut guard) = self.prefs.lock() {
            *guard = prefs;
        }
    }

    /// 从常规 RPC 返回中被动缓存会话标题，用于通知展示友好标题。
    pub fn observe_reply(&self, hub_id: &str, reply: &Reply) {
        let Ok(mut titles) = self.titles.lock() else {
            return;
        };
        match reply {
            Reply::Sessions { sessions } => {
                for session in sessions {
                    if !session.title.trim().is_empty() {
                        titles.insert(
                            (hub_id.to_owned(), session.id.clone()),
                            session.title.clone(),
                        );
                    }
                }
            }
            Reply::Session(session) | Reply::SessionDetail { session, .. }
                if !session.title.trim().is_empty() =>
            {
                titles.insert(
                    (hub_id.to_owned(), session.id.clone()),
                    session.title.clone(),
                );
            }
            _ => {}
        }
    }

    /// 在 Rust 原生线程直接消费实时事件：更新标题表，按偏好发送系统通知。
    pub fn handle_envelope(&self, app: &AppHandle, hub_id: &str, envelope: &EventEnvelope) {
        if let Event::SessionUpdated { session } = &envelope.event
            && !session.title.trim().is_empty()
            && let Ok(mut titles) = self.titles.lock()
        {
            titles.insert(
                (hub_id.to_owned(), session.id.clone()),
                session.title.clone(),
            );
        }

        let prefs = self.prefs.lock().map(|g| *g).unwrap_or_default();
        let Some(body) = self.build_notification_body(prefs, &envelope.event) else {
            return;
        };

        // 按 Hub 维度的严格序号去重，防止重连或广播边界重复弹出同一条通知。
        if let Ok(mut seqs) = self.last_notified_seq.lock() {
            let entry = seqs.entry(hub_id.to_owned()).or_insert(0);
            if envelope.seq <= *entry {
                return;
            }
            *entry = envelope.seq;
        }

        let title = envelope
            .session_id
            .as_deref()
            .and_then(|sid| {
                self.titles
                    .lock()
                    .ok()
                    .and_then(|t| t.get(&(hub_id.to_owned(), sid.to_owned())).cloned())
            })
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "MeshAgent".to_owned());

        if let Err(err) = app.notification().builder().title(title).body(body).show() {
            tracing::warn!("移动端原生系统通知发送失败: {err}");
        }
    }

    fn build_notification_body(&self, prefs: NotifyPrefs, event: &Event) -> Option<String> {
        match event {
            Event::TurnFinished {
                ok: true,
                interrupted: false,
                ..
            } if prefs.done => Some("已完成".to_owned()),
            Event::TurnFinished {
                ok: false,
                interrupted: false,
                error,
                ..
            } if prefs.failed => {
                let detail = error
                    .as_ref()
                    .map(|e| e.detail.trim())
                    .filter(|s| !s.is_empty());
                Some(match detail {
                    Some(msg) => format!("出错：{msg}"),
                    None => "执行出错".to_owned(),
                })
            }
            Event::ApprovalRequested { request } if prefs.approval => {
                let tool = request.tool_name.trim();
                Some(if tool.is_empty() {
                    "等待审批".to_owned()
                } else {
                    format!("等待审批：{tool}")
                })
            }
            Event::QuestionRequested { .. } if prefs.approval => Some("等待回答".to_owned()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use mesh_protocol::{ApprovalRequest, ErrorCode, ErrorPayload};

    use super::*;

    #[test]
    fn builds_bodies_respecting_notify_prefs() {
        let notifier = MobileNotifier::new();
        let done = Event::TurnFinished {
            turn_id: "t1".into(),
            ok: true,
            interrupted: false,
            error: None,
            duration_ms: 10,
            wait_ms: 0,
            model: None,
            provider: None,
            account_id: None,
            usage: None,
        };
        let all_on = NotifyPrefs::default();
        assert_eq!(
            notifier.build_notification_body(all_on, &done).as_deref(),
            Some("已完成")
        );
        let done_off = NotifyPrefs {
            done: false,
            ..all_on
        };
        assert_eq!(notifier.build_notification_body(done_off, &done), None);

        let failed = Event::TurnFinished {
            turn_id: "t2".into(),
            ok: false,
            interrupted: false,
            error: Some(ErrorPayload::new(ErrorCode::TurnFailed, "权限被拒")),
            duration_ms: 10,
            wait_ms: 0,
            model: None,
            provider: None,
            account_id: None,
            usage: None,
        };
        assert_eq!(
            notifier.build_notification_body(all_on, &failed).as_deref(),
            Some("出错：权限被拒")
        );

        let approval = Event::ApprovalRequested {
            request: ApprovalRequest {
                id: "a1".into(),
                session_id: "s1".into(),
                tool_name: "Bash".into(),
                summary: "ls".into(),
                detail: None,
                created_at: 0,
            },
        };
        assert_eq!(
            notifier
                .build_notification_body(all_on, &approval)
                .as_deref(),
            Some("等待审批：Bash")
        );
    }
}
