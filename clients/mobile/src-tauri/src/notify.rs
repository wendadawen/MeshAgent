//! 移动端原生系统通知引擎：直接消费 `HubPool` 实时事件并触发系统通知，不经过 WebView JS，
//! 彻底解决 Android/iOS 应用切到后台后 WebView 冻结导致漏通知或延迟补弹的问题。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use mesh_protocol::{Event, EventEnvelope, Reply};
use serde::Deserialize;
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

const MAX_TITLE_CACHE: usize = 512;
type PendingKey = (Option<String>, String);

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
    /// 断线重连进入补齐窗口时记录 `latest_seq`，抑制历史补齐风暴并仅对未结审批/提问做单条汇总。
    catchup_until: Mutex<HashMap<String, u64>>,
    /// 补齐窗口内仍处于挂起态的审批/提问 `(session_id, request_id)`（按 hub 分组，同 ID 自动去重且随回合结束清理）。
    catchup_pending: Mutex<HashMap<String, HashSet<PendingKey>>>,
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

    /// 连接就绪时同步游标：若检测到 Hub 建库重置（序号倒退）则复位去重游标，并标记补齐抑制窗口。
    pub fn on_connected(&self, hub_id: &str, latest_seq: u64) {
        let prev_seq = if let Ok(mut seqs) = self.last_notified_seq.lock() {
            let entry = seqs.entry(hub_id.to_owned()).or_insert(0);
            if *entry > latest_seq {
                *entry = 0;
            }
            *entry
        } else {
            0
        };
        if let Ok(mut pending) = self.catchup_pending.lock() {
            pending.remove(hub_id);
        }
        if let Ok(mut catchup) = self.catchup_until.lock() {
            if latest_seq > 0 && prev_seq < latest_seq {
                catchup.insert(hub_id.to_owned(), latest_seq);
            } else {
                catchup.remove(hub_id);
            }
        }
    }

    /// 移除 Hub 时彻底清理该 Hub 的缓存状态，防止内存滞留。
    pub fn clear_hub(&self, hub_id: &str) {
        if let Ok(mut titles) = self.titles.lock() {
            titles.retain(|(hid, _), _| hid != hub_id);
        }
        if let Ok(mut seqs) = self.last_notified_seq.lock() {
            seqs.remove(hub_id);
        }
        if let Ok(mut catchup) = self.catchup_until.lock() {
            catchup.remove(hub_id);
        }
        if let Ok(mut pending) = self.catchup_pending.lock() {
            pending.remove(hub_id);
        }
    }

    fn cache_title(&self, hub_id: &str, session_id: &str, title: &str) {
        if title.trim().is_empty() {
            return;
        }
        let Ok(mut titles) = self.titles.lock() else {
            return;
        };
        let key = (hub_id.to_owned(), session_id.to_owned());
        if !titles.contains_key(&key) && titles.len() >= MAX_TITLE_CACHE {
            // 超出容量上限时淘汰一半旧键，保持 O(1) 均摊与有界内存占用。
            let drop_count = MAX_TITLE_CACHE / 2;
            let keys: Vec<_> = titles.keys().take(drop_count).cloned().collect();
            for old in keys {
                titles.remove(&old);
            }
        }
        titles.insert(key, title.to_owned());
    }

    /// 从常规 RPC 返回中被动缓存会话标题，用于通知展示友好标题。
    pub fn observe_reply(&self, hub_id: &str, reply: &Reply) {
        match reply {
            Reply::Sessions { sessions } => {
                for session in sessions {
                    self.cache_title(hub_id, &session.id, &session.title);
                }
            }
            Reply::Session(session) | Reply::SessionDetail { session, .. } => {
                self.cache_title(hub_id, &session.id, &session.title);
            }
            _ => {}
        }
    }

    /// 在 Rust 原生线程直接消费实时事件：更新标题表，抑制补齐风暴，按偏好发送系统通知。
    pub fn handle_envelope(&self, app: &AppHandle, hub_id: &str, envelope: &EventEnvelope) {
        if let Event::SessionUpdated { session } = &envelope.event {
            self.cache_title(hub_id, &session.id, &session.title);
        }

        let prefs = self.prefs.lock().map(|g| *g).unwrap_or_default();

        // 若处于断线补齐窗口内，只跟踪仍未解决的审批/提问，避免一口气弹几十条过时历史通知。
        let in_catchup = self
            .catchup_until
            .lock()
            .ok()
            .and_then(|map| map.get(hub_id).copied());
        if let Some(target_seq) = in_catchup {
            if envelope.seq <= target_seq {
                self.track_catchup_pending(hub_id, envelope.session_id.as_deref(), &envelope.event);
                if let Ok(mut seqs) = self.last_notified_seq.lock() {
                    let entry = seqs.entry(hub_id.to_owned()).or_insert(0);
                    if envelope.seq > *entry {
                        *entry = envelope.seq;
                    }
                }
                if envelope.seq == target_seq {
                    self.finish_catchup(app, hub_id, prefs);
                }
                return;
            }
            self.finish_catchup(app, hub_id, prefs);
        }

        // 所有非补齐事件一律推进已见序号，避免静默事件滞后导致重连时误判补齐窗口或重复推送。
        let already_seen = if let Ok(mut seqs) = self.last_notified_seq.lock() {
            let entry = seqs.entry(hub_id.to_owned()).or_insert(0);
            if envelope.seq <= *entry {
                true
            } else {
                *entry = envelope.seq;
                false
            }
        } else {
            false
        };
        if already_seen {
            return;
        }

        let Some(body) = self.build_notification_body(prefs, &envelope.event) else {
            return;
        };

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

    fn track_catchup_pending(&self, hub_id: &str, session_id: Option<&str>, event: &Event) {
        let Ok(mut pending) = self.catchup_pending.lock() else {
            return;
        };
        let set = pending.entry(hub_id.to_owned()).or_default();
        let sid = session_id.map(str::to_owned);
        match event {
            Event::ApprovalRequested { request } if !request.awaiting_parent => {
                set.insert((sid, request.id.clone()));
            }
            Event::ApprovalResolved { approval_id, .. } => {
                set.retain(|(_, id)| id != approval_id);
            }
            Event::QuestionRequested { request } if !request.awaiting_parent => {
                set.insert((sid, request.id.clone()));
            }
            Event::QuestionResolved { question_id, .. } => {
                set.retain(|(_, id)| id != question_id);
            }
            Event::RequestEscalated { request_id, .. } => {
                set.insert((sid, request_id.clone()));
            }
            Event::TurnFinished { .. } | Event::SessionCleared => {
                if let Some(target) = session_id {
                    set.retain(|(s, _)| s.as_deref() != Some(target));
                }
            }
            _ => {}
        }
    }

    /// 广播通道溢出跳帧时结算所有未完结补齐窗口，防止目标 seq 被跳过导致待审批汇总永不触发。
    pub fn flush_all_catchups(&self, app: &AppHandle) {
        let hubs: Vec<String> = self
            .catchup_until
            .lock()
            .ok()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        if hubs.is_empty() {
            return;
        }
        let prefs = self.prefs.lock().map(|g| *g).unwrap_or_default();
        for hub_id in hubs {
            self.finish_catchup(app, &hub_id, prefs);
        }
    }

    fn finish_catchup(&self, app: &AppHandle, hub_id: &str, prefs: NotifyPrefs) {
        if let Ok(mut catchup) = self.catchup_until.lock() {
            catchup.remove(hub_id);
        }
        let unresolved = self
            .catchup_pending
            .lock()
            .ok()
            .and_then(|mut map| map.remove(hub_id))
            .map_or(0, |set| set.len());
        if unresolved > 0 && prefs.approval {
            let body = if unresolved == 1 {
                "有 1 条待处理的审批或提问".to_owned()
            } else {
                format!("有 {unresolved} 条待处理的审批或提问")
            };
            if let Err(err) = app
                .notification()
                .builder()
                .title("MeshAgent")
                .body(body)
                .show()
            {
                tracing::warn!("移动端补齐汇总通知发送失败: {err}");
            }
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
            Event::ApprovalRequested { request } if prefs.approval && !request.awaiting_parent => {
                let tool = request.tool_name.trim();
                Some(if tool.is_empty() {
                    "等待审批".to_owned()
                } else {
                    format!("等待审批：{tool}")
                })
            }
            Event::QuestionRequested { request } if prefs.approval && !request.awaiting_parent => {
                Some("等待回答".to_owned())
            }
            Event::RequestEscalated { is_question, .. } if prefs.approval => {
                Some(if *is_question {
                    "子会话提问已上报，需人工回答".to_owned()
                } else {
                    "子会话审批已上报，需人工处理".to_owned()
                })
            }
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
            external_id: None,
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
            external_id: None,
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
                history: None,
                summary: "ls".into(),
                detail: None,
                awaiting_parent: false,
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
