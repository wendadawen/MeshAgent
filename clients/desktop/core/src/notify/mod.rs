//! 桌面端系统通知管理器：复用 `mesh-connector` 的 `NotificationRelay` 与 5 槽优先级池，
//! 通过 `HostEvent::NotifyShow` / `HostEvent::NotifyDismiss` 交由 Electron 原生通知展示与撤回。

mod slots;

use std::sync::{Arc, Mutex};

pub use mesh_connector::notify::{NotificationRelay, NotifyTarget};
use mesh_connector::{BridgeEventDto, FileHubStore};
use mesh_protocol::EventEnvelope;

use crate::commands::{HostEvent, HostEventSink};

pub struct DesktopNotifier {
    hubs: Arc<FileHubStore>,
    relay: Arc<NotificationRelay>,
    sink: HostEventSink,
    slots: Mutex<slots::NotificationSlots>,
}

impl DesktopNotifier {
    pub fn new(
        hubs: Arc<FileHubStore>,
        relay: Arc<NotificationRelay>,
        sink: HostEventSink,
    ) -> Arc<Self> {
        Arc::new(Self {
            hubs,
            relay,
            sink,
            slots: Mutex::new(slots::NotificationSlots::default()),
        })
    }

    fn slots(&self) -> std::sync::MutexGuard<'_, slots::NotificationSlots> {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 校验已配对 Hub 白名单并占用槽位后，向 Electron 发送系统通知展示指令。
    pub fn show(self: &Arc<Self>, title: String, body: String, target: Option<NotifyTarget>) {
        let clean_target = target.and_then(NotifyTarget::sanitize);
        let notifier = Arc::clone(self);
        tokio::spawn(async move {
            if let Some(target) = &clean_target {
                let hubs = Arc::clone(&notifier.hubs);
                let hub_id = target.hub_id.clone();
                if !tokio::task::spawn_blocking(move || hubs.has_hub(&hub_id))
                    .await
                    .unwrap_or(false)
                {
                    return;
                }
            }
            let Some((id, evicted)) = notifier.slots().allocate(clean_target.as_ref()) else {
                return;
            };
            if let Some(evicted_id) = evicted {
                notifier.sink.send(HostEvent::NotifyDismiss {
                    ids: vec![evicted_id],
                });
            }
            notifier.sink.send(HostEvent::NotifyShow {
                id,
                title,
                body,
                target: clean_target,
            });
        });
    }

    /// Electron 上报用户点击了某条系统通知（附带窗口当时是否已存在）。
    pub fn handle_click(
        self: &Arc<Self>,
        notification_id: &str,
        target: Option<NotifyTarget>,
        window_existed: bool,
    ) {
        if !self.slots().remove_by_id(notification_id) {
            return;
        }
        let clean_target = target.and_then(NotifyTarget::sanitize);
        let notifier = Arc::clone(self);
        tokio::spawn(async move {
            let valid = match clean_target {
                Some(target) => {
                    let hubs = Arc::clone(&notifier.hubs);
                    let hub_id = target.hub_id.clone();
                    let ok = tokio::task::spawn_blocking(move || hubs.has_hub(&hub_id))
                        .await
                        .unwrap_or(false);
                    ok.then_some(target)
                }
                None => None,
            };
            let Some(target) = valid else {
                return;
            };
            if let Some(target) = notifier.relay.route(target, window_existed) {
                notifier
                    .sink
                    .emit_bridge(BridgeEventDto::NotificationClicked { target });
            }
        });
    }

    /// Electron 上报系统通知已自然关闭时回收槽位。
    pub fn handle_closed(&self, notification_id: &str) {
        self.slots().remove_by_id(notification_id);
    }

    /// 消费事件流：自动撤回已解决的审批/提问与已读/归档会话的通知卡片。
    pub fn handle_events(&self, hub_id: &str, envelopes: &[EventEnvelope]) {
        let ids = self.slots().dismiss_for_events(hub_id, envelopes);
        if !ids.is_empty() {
            self.sink.send(HostEvent::NotifyDismiss { ids });
        }
    }

    /// 主窗口重新获焦时撤回信息类通知（done / failed），保留待审批与待回答提醒。
    pub fn dismiss_informational(&self) {
        let ids = self.slots().dismiss_informational();
        if !ids.is_empty() {
            self.sink.send(HostEvent::NotifyDismiss { ids });
        }
    }

    /// 撤回指定会话的全部通知卡片。
    pub fn dismiss_session(&self, hub_id: &str, session_id: &str) {
        let ids = self.slots().dismiss_session(hub_id, session_id);
        if !ids.is_empty() {
            self.sink.send(HostEvent::NotifyDismiss { ids });
        }
    }

    /// 移除 Hub 时彻底清空该 Hub 关联的通知槽位与卡片。
    pub fn clear_hub(&self, hub_id: &str) {
        let ids = self.slots().clear_hub(hub_id);
        if !ids.is_empty() {
            self.sink.send(HostEvent::NotifyDismiss { ids });
        }
    }
}
