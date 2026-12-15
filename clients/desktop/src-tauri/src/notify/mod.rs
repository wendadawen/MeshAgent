//! 桌面端系统通知适配层：
//! - macOS：直接使用事件驱动 `UNUserNotificationCenter`（经 `mac-usernotifications`）+ 有界槽位池，
//!   彻底杜绝旧版 `NSUserNotificationCenter` 的 `NSTimer` 轮询风暴、主线程同步 XPC 阻塞与通知线程泄漏；
//! - Windows / Linux：沿用 `tauri-plugin-notification` 展示与动作点击桥接。
//! - 点击校验与单槽状态机统一复用 `mesh-connector`。

#[cfg(any(target_os = "macos", test))]
mod slots;

use std::sync::Arc;

#[cfg(target_os = "macos")]
use std::sync::Mutex;
#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(not(target_os = "macos"))]
use mesh_connector::notify::{EXTRA_TARGET_KEY, TAP_ACTION_ID};
pub use mesh_connector::notify::{NotificationRelay, NotifyTarget};
use mesh_connector::{BRIDGE_EVENT_NAME, BridgeEventDto, FileHubStore};
#[cfg(target_os = "macos")]
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter};
#[cfg(not(target_os = "macos"))]
use tauri_plugin_notification::{ActionPerformed, NotificationExt};
#[cfg(target_os = "macos")]
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

/// macOS 单条通知最长跟踪时间：显式传入超时以走纯事件驱动分支（绝不触发 `poll_until_dismissed` 轮询）。
#[cfg(target_os = "macos")]
const MAC_NOTIFICATION_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// 将已确认的通知点击路由到前端：在后台线程完成已配对 Hub 白名单核验，主线程仅唤窗与转发事件。
fn dispatch_tap(
    app: &AppHandle,
    hubs: &FileHubStore,
    relay: &Arc<NotificationRelay>,
    target: Option<NotifyTarget>,
) {
    let valid_target = target.filter(|t| hubs.has_hub(&t.hub_id));
    let ui_handle = app.clone();
    let ui_relay = Arc::clone(relay);
    if let Err(err) = app.run_on_main_thread(move || {
        let window_existed = crate::reveal_main_window(&ui_handle);
        let Some(target) = valid_target else {
            return;
        };
        if let Some(target) = ui_relay.route(target, window_existed)
            && let Err(err) = ui_handle.emit(
                BRIDGE_EVENT_NAME,
                BridgeEventDto::NotificationClicked {
                    target: target.clone(),
                },
            )
        {
            tracing::warn!("转发通知点击事件失败，暂存待取: {err}");
            ui_relay.stash_failed_emit(target);
        }
    }) {
        tracing::warn!("调度通知点击主线程处理失败: {err}");
    }
}

#[cfg(target_os = "macos")]
pub struct DesktopNotifier {
    app: AppHandle,
    hubs: Arc<FileHubStore>,
    relay: Arc<NotificationRelay>,
    slots: Mutex<slots::NotificationSlots<JoinHandle<()>>>,
    send_lock: AsyncMutex<()>,
    auth_once: OnceCell<()>,
}

#[cfg(target_os = "macos")]
impl DesktopNotifier {
    /// 初始化 macOS 事件驱动通知管理器；仅在 `.app` 打包环境下提前安装代理并校验授权。
    pub fn init(
        app: &AppHandle,
        hubs: Arc<FileHubStore>,
        relay: Arc<NotificationRelay>,
    ) -> Arc<Self> {
        let notifier = Arc::new(Self {
            app: app.clone(),
            hubs,
            relay,
            slots: Mutex::new(slots::NotificationSlots::default()),
            send_lock: AsyncMutex::new(()),
            auth_once: OnceCell::new(),
        });
        if mac_usernotifications::check_bundle().is_ok() {
            let boot = Arc::clone(&notifier);
            tauri::async_runtime::spawn(async move {
                boot.ensure_authorized().await;
            });
        }
        notifier
    }

    /// 发送桌面通知并在 Tokio 异步任务上纯事件驱动等待点击（零轮询定时器、零每通知独立 OS 线程）。
    pub fn show(self: &Arc<Self>, title: String, body: String, target: Option<NotifyTarget>) {
        if mac_usernotifications::check_bundle().is_err() {
            tracing::debug!("当前进程未运行在 .app 包内，跳过 macOS 系统通知");
            return;
        }
        let clean_target = target.and_then(NotifyTarget::sanitize);
        let thread_id = slots::thread_id_for(clean_target.as_ref());
        let alloc = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.allocate(clean_target.as_ref())
        };
        if let Some(prev) = alloc.displaced_handle {
            prev.abort();
        }

        let notifier = Arc::clone(self);
        let slot_idx = alloc.slot_idx;
        let generation = alloc.generation;
        let notification_id = alloc.notification_id;
        let task = tauri::async_runtime::spawn(async move {
            notifier.ensure_authorized().await;
            let handle = {
                let _guard = notifier.send_lock.lock().await;
                if !notifier.is_current(slot_idx, generation) {
                    return;
                }
                match mac_usernotifications::Notification::new()
                    .title(title)
                    .message(body)
                    .id(&notification_id)
                    .thread_id(thread_id)
                    .timeout(MAC_NOTIFICATION_TTL)
                    .send()
                    .await
                {
                    Ok(handle) => handle,
                    Err(err) => {
                        tracing::warn!("macOS 系统通知发送失败: {err}");
                        notifier.complete_if_current(slot_idx, generation);
                        return;
                    }
                }
            };
            if !notifier.is_current(slot_idx, generation) {
                return;
            }
            match handle.response().await {
                Ok(resp) => {
                    if !notifier.complete_if_current(slot_idx, generation) {
                        return;
                    }
                    if resp.is_default_action() {
                        dispatch_tap(&notifier.app, &notifier.hubs, &notifier.relay, clean_target);
                    }
                }
                Err(err) => {
                    notifier.complete_if_current(slot_idx, generation);
                    tracing::debug!("macOS 系统通知响应等待结束: {err}");
                }
            }
        });

        let stale = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.attach_handle(slot_idx, generation, task)
        };
        if let Some(handle) = stale {
            handle.abort();
        }
    }

    /// 移除指定 Hub 对应的全部待响应通知并从通知中心清除其横幅。
    pub fn clear_hub(self: &Arc<Self>, hub_id: &str) {
        let cleared = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.clear_hub(hub_id)
        };
        if cleared.is_empty() {
            return;
        }
        let mut to_close = Vec::with_capacity(cleared.len());
        for (slot_idx, notification_id, handle) in cleared {
            if let Some(handle) = handle {
                handle.abort();
            }
            to_close.push((slot_idx, notification_id));
        }
        if mac_usernotifications::check_bundle().is_err() {
            return;
        }
        let notifier = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let _guard = notifier.send_lock.lock().await;
            for (slot_idx, notification_id) in to_close {
                if !notifier.is_slot_occupied(slot_idx) {
                    mac_usernotifications::close_delivered(&notification_id).await;
                }
            }
        });
    }

    async fn ensure_authorized(&self) {
        self.auth_once
            .get_or_init(|| async {
                match mac_usernotifications::get_notification_settings().await {
                    Ok(settings)
                        if settings.authorization_status
                            == mac_usernotifications::AuthorizationStatus::NotDetermined =>
                    {
                        if let Err(err) = mac_usernotifications::request_auth().await {
                            tracing::warn!("请求 macOS 系统通知权限失败: {err}");
                        }
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!("读取 macOS 系统通知权限状态失败: {err}");
                    }
                }
            })
            .await;
    }

    fn is_current(&self, slot_idx: usize, generation: u64) -> bool {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_current(slot_idx, generation)
    }

    fn is_slot_occupied(&self, slot_idx: usize) -> bool {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_occupied(slot_idx)
    }

    fn complete_if_current(&self, slot_idx: usize, generation: u64) -> bool {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .complete_if_current(slot_idx, generation)
    }
}

#[cfg(not(target_os = "macos"))]
pub struct DesktopNotifier {
    app: AppHandle,
}

#[cfg(not(target_os = "macos"))]
impl DesktopNotifier {
    /// 初始化 Windows / Linux 系统通知监听。
    pub fn init(
        app: &AppHandle,
        hubs: Arc<FileHubStore>,
        relay: Arc<NotificationRelay>,
    ) -> Arc<Self> {
        let handle = app.clone();
        if let Err(err) = app.notification().on_action(move |action| {
            let Some(target) = parse_tap(action) else {
                return;
            };
            dispatch_tap(&handle, &hubs, &relay, target);
        }) {
            tracing::warn!("注册系统通知点击监听失败: {err}");
        }
        Arc::new(Self { app: app.clone() })
    }

    /// 以 MeshAgent 身份发送桌面系统通知；可选携带已清洗的白名单定位目标，非法目标自动退化为普通通知。
    pub fn show(self: &Arc<Self>, title: String, body: String, target: Option<NotifyTarget>) {
        let mut builder = self.app.notification().builder().title(title).body(body);
        if let Some(value) = target.and_then(NotifyTarget::into_extra_value) {
            builder = builder.extra(EXTRA_TARGET_KEY, value);
        }
        if let Err(err) = builder.show() {
            tracing::warn!("系统通知发送失败: {err}");
        }
    }

    pub fn clear_hub(self: &Arc<Self>, _hub_id: &str) {}
}

/// 解析插件点击动作：仅放行 `"tap"`，且只读 `extra[EXTRA_TARGET_KEY]` 白名单字段。
#[cfg(not(target_os = "macos"))]
pub fn parse_tap(action: &ActionPerformed) -> Option<Option<NotifyTarget>> {
    if action.action_id() != TAP_ACTION_ID {
        return None;
    }
    let target = action
        .notification()
        .and_then(|n| n.extra().get(EXTRA_TARGET_KEY))
        .and_then(NotifyTarget::from_extra_value);
    Some(target)
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_unbundled_test_process_fails_check_bundle_cleanly() {
        assert_eq!(
            mac_usernotifications::check_bundle(),
            Err(mac_usernotifications::Error::NoBundleIdentifier)
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn parse_tap_keeps_only_whitelisted_ids_and_ignores_non_tap_actions()
    -> Result<(), Box<dyn std::error::Error>> {
        use mesh_connector::notify::{EXTRA_TARGET_KEY, NotifyTarget, NotifyTargetKind};
        use serde_json::json;
        use tauri_plugin_notification::ActionPerformed;

        use super::parse_tap;

        let tap: ActionPerformed = serde_json::from_value(json!({
            "actionId": "tap",
            "notification": {
                "id": 7, "title": "敏感标题", "body": "secret=token-123",
                "extra": {
                    EXTRA_TARGET_KEY: {
                        "hubId": " hub-1 ", "sessionId": "sess-1", "kind": "question",
                        "requestId": "req-3", "turnId": "bad id", "body": "drop", "token": "drop"
                    },
                    "secret": "drop"
                }
            }
        }))?;
        assert_eq!(
            parse_tap(&tap),
            Some(Some(NotifyTarget {
                hub_id: "hub-1".into(),
                session_id: Some("sess-1".into()),
                kind: NotifyTargetKind::Question,
                turn_id: None,
                request_id: Some("req-3".into()),
            }))
        );
        let plain: ActionPerformed = serde_json::from_value(
            json!({ "actionId": "tap", "notification": { "id": 8, "title": "普通", "body": "无目标" } }),
        )?;
        assert_eq!(parse_tap(&plain), Some(None));
        let dismiss: ActionPerformed =
            serde_json::from_value(json!({ "actionId": "dismiss", "notification": { "id": 9 } }))?;
        assert_eq!(parse_tap(&dismiss), None);
        Ok(())
    }
}
