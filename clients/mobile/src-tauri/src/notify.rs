//! 移动端原生系统通知引擎：直接消费 `HubPool` 实时事件并触发系统通知，不经过 WebView JS，
//! 彻底解决 Android/iOS 应用切到后台后 WebView 冻结导致漏通知或延迟补弹的问题。

mod state;

use std::collections::BTreeMap;
use std::sync::Mutex;

use mesh_protocol::{Event, EventEnvelope, Reply};
use serde::Deserialize;
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

use self::state::{HubNotifyState, effective_session_id};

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct NotificationPayload {
    title: String,
    body: String,
}

/// 移动端原生通知状态（按 Hub 隔离会话归属、标题、补齐窗口与事件去重，纯内存、零额外 RPC）。
#[derive(Default)]
pub struct MobileNotifier {
    prefs: Mutex<NotifyPrefs>,
    hubs: Mutex<BTreeMap<String, HubNotifyState>>,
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

    /// 连接就绪时同步游标：若检测到 Hub 建库重置（序号倒退）则复位该 Hub 全部状态，并标记补齐抑制窗口。
    pub fn on_connected(&self, hub_id: &str, latest_seq: u64) {
        let Ok(mut hubs) = self.hubs.lock() else {
            return;
        };
        hubs.entry(hub_id.to_owned())
            .or_default()
            .on_connected(latest_seq);
    }

    /// 移除 Hub 时彻底清理该 Hub 的缓存状态，防止内存滞留或跨 Hub 残留。
    pub fn clear_hub(&self, hub_id: &str) {
        if let Ok(mut hubs) = self.hubs.lock() {
            hubs.remove(hub_id);
        }
    }

    /// 从常规 RPC 返回中被动缓存会话标题与真实归属（`parent_id`），用于协作降噪与友好标题展示。
    pub fn observe_reply(&self, hub_id: &str, reply: &Reply) {
        let Ok(mut hubs) = self.hubs.lock() else {
            return;
        };
        let state = hubs.entry(hub_id.to_owned()).or_default();
        match reply {
            Reply::Sessions { sessions } => {
                for session in sessions {
                    state.record_session(session, None);
                }
            }
            Reply::Session(session) | Reply::SessionDetail { session, .. } => {
                state.record_session(session, None);
            }
            Reply::Events { events, .. } => {
                for envelope in events {
                    if let Event::SessionUpdated { session } = &envelope.event {
                        state.record_session(session, Some(envelope.seq));
                    }
                }
            }
            _ => {}
        }
    }

    /// 在 Rust 原生线程直接消费实时事件：按 Hub 隔离归属与去重，抑制协作与补齐噪声并发送系统通知。
    pub fn handle_envelope(&self, app: &AppHandle, hub_id: &str, envelope: &EventEnvelope) {
        for payload in self.process_envelope(hub_id, envelope) {
            show_notification(app, payload, "移动端原生系统通知发送失败");
        }
    }

    /// 广播通道溢出跳帧时结算所有未完结补齐窗口，防止目标 seq 被跳过导致待审批汇总永不触发。
    pub fn flush_all_catchups(&self, app: &AppHandle) {
        for payload in self.drain_catchups() {
            show_notification(app, payload, "移动端补齐汇总通知发送失败");
        }
    }

    fn process_envelope(&self, hub_id: &str, envelope: &EventEnvelope) -> Vec<NotificationPayload> {
        let prefs = self.prefs.lock().map(|g| *g).unwrap_or_default();
        let Ok(mut hubs) = self.hubs.lock() else {
            return Vec::new();
        };
        let state = hubs.entry(hub_id.to_owned()).or_default();
        let mut out = Vec::new();

        // `seq == 0` 为工作区瞬态流式帧，不推进序号、不关闭补齐窗口、不触发系统通知。
        if envelope.seq == 0 || envelope.seq <= state.last_seen_seq {
            return out;
        }

        let sid = effective_session_id(envelope.session_id.as_deref(), &envelope.event);

        if let Some(target_seq) = state.catchup_until {
            if envelope.seq <= target_seq {
                state.last_seen_seq = envelope.seq;
                if let Event::SessionUpdated { session } = &envelope.event {
                    state.record_session(session, Some(envelope.seq));
                }
                state.track_catchup_event(sid, &envelope.event);
                if envelope.seq == target_seq
                    && let Some(summary) = state.finish_catchup(prefs)
                {
                    out.push(summary);
                }
                return out;
            }
            if let Some(summary) = state.finish_catchup(prefs) {
                out.push(summary);
            }
        }

        state.last_seen_seq = envelope.seq;
        if let Event::SessionUpdated { session } = &envelope.event {
            state.record_session(session, Some(envelope.seq));
        }
        if let Some(payload) = state.handle_live_event(prefs, sid, &envelope.event) {
            out.push(payload);
        }
        out
    }

    fn drain_catchups(&self) -> Vec<NotificationPayload> {
        let prefs = self.prefs.lock().map(|g| *g).unwrap_or_default();
        let Ok(mut hubs) = self.hubs.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for state in hubs.values_mut() {
            if state.catchup_until.is_some()
                && let Some(summary) = state.finish_catchup(prefs)
            {
                out.push(summary);
            }
        }
        out
    }
}

fn show_notification(app: &AppHandle, payload: NotificationPayload, context: &str) {
    if let Err(err) = app
        .notification()
        .builder()
        .title(payload.title)
        .body(payload.body)
        .show()
    {
        tracing::warn!("{context}: {err}");
    }
}

#[cfg(test)]
mod tests;
