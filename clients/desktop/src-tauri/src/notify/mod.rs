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
use mesh_protocol::Event;
use mesh_protocol::EventEnvelope;
use tauri::{AppHandle, Emitter};
#[cfg(not(target_os = "macos"))]
use tauri_plugin_notification::{ActionPerformed, NotificationExt};
#[cfg(target_os = "macos")]
use tokio::sync::Mutex as AsyncMutex;

/// macOS 单条通知最长跟踪时间：显式传入超时以走纯事件驱动分支（绝不触发 `poll_until_dismissed` 轮询）。
#[cfg(target_os = "macos")]
const MAC_NOTIFICATION_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// 将已确认的通知点击路由到前端：在后台线程完成已配对 Hub 白名单核验，主线程仅唤窗与转发事件。
fn dispatch_tap(
    app: &AppHandle,
    hubs: &Arc<FileHubStore>,
    relay: &Arc<NotificationRelay>,
    target: Option<NotifyTarget>,
) {
    let hubs = Arc::clone(hubs);
    let ui_handle = app.clone();
    let ui_relay = Arc::clone(relay);
    tauri::async_runtime::spawn_blocking(move || {
        let valid_target = target.filter(|t| hubs.has_hub(&t.hub_id));
        if let Err(err) = ui_handle.clone().run_on_main_thread(move || {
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
    });
}

#[cfg(target_os = "macos")]
pub struct DesktopNotifier {
    app: AppHandle,
    hubs: Arc<FileHubStore>,
    relay: Arc<NotificationRelay>,
    slots: Mutex<slots::NotificationSlots>,
    auth_lock: AsyncMutex<()>,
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
            auth_lock: AsyncMutex::new(()),
        });
        if mac_usernotifications::check_bundle().is_ok() {
            let boot = Arc::clone(&notifier);
            tauri::async_runtime::spawn(async move {
                boot.ensure_authorized().await;
                let delivered = mac_usernotifications::get_delivered_notification_ids().await;
                for id in delivered {
                    if id.starts_with("mesh-notify-") && !boot.slots().has_active_id(&id) {
                        mac_usernotifications::close_delivered(&id).await;
                    }
                }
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
        let mut allocation = self.slots().allocate(clean_target.as_ref());
        let notifier = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let id = allocation.notification_id();
            let authorize = async {
                if let Some(target) = &clean_target {
                    let hubs = Arc::clone(&notifier.hubs);
                    let hub_id = target.hub_id.clone();
                    if !tauri::async_runtime::spawn_blocking(move || hubs.has_hub(&hub_id))
                        .await
                        .unwrap_or(false)
                    {
                        return false;
                    }
                }
                notifier.ensure_authorized().await
            };
            let send = async {
                let thread_id = match &clean_target {
                    Some(target) => format!("mesh:{}", target.hub_id),
                    None => "mesh:general".into(),
                };
                match mac_usernotifications::Notification::new()
                    .title(title)
                    .message(body)
                    .id(&id)
                    .thread_id(thread_id)
                    .timeout(MAC_NOTIFICATION_TTL)
                    .send()
                    .await
                {
                    Ok(handle) => Some(handle.response()),
                    Err(err) => {
                        tracing::warn!("macOS 系统通知发送失败: {err}");
                        None
                    }
                }
            };
            let close = async {
                mac_usernotifications::cancel_pending(&id).await;
                mac_usernotifications::close_delivered(&id).await;
            };
            let response = allocation.deliver(authorize, send, close).await;
            if !notifier.slots().complete(&allocation) {
                return;
            }
            match response {
                Some(Ok(resp)) if resp.is_default_action() => {
                    dispatch_tap(&notifier.app, &notifier.hubs, &notifier.relay, clean_target);
                }
                Some(Err(err)) => tracing::debug!("macOS 系统通知响应等待结束: {err}"),
                _ => {}
            }
        });
    }

    fn slots(&self) -> std::sync::MutexGuard<'_, slots::NotificationSlots> {
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn clear_hub(&self, hub_id: &str) {
        self.slots().clear_hub(hub_id);
    }

    /// 打开或聚焦指定会话时撤回该会话在通知中心里的未消提醒。
    pub fn dismiss_session(&self, hub_id: &str, session_id: &str) {
        self.slots().dismiss_session(hub_id, session_id);
    }

    /// 主窗口回到前台时清理历史普通完成/失败提醒，保留其他会话尚未处理的审批与提问。
    pub fn dismiss_informational(&self) {
        self.slots().dismiss_informational();
    }

    /// 收到实时事件流时自动撤回已解决的审批/提问、归档会话与结束回合的过期通知。
    pub fn handle_events(&self, hub_id: &str, events: &[EventEnvelope]) {
        let mut slots = self.slots();
        for env in events {
            let sid = env.session_id.as_deref().filter(|s| !s.trim().is_empty());
            match &env.event {
                Event::ApprovalResolved { approval_id, .. } => {
                    slots.dismiss_request(hub_id, sid, approval_id);
                }
                Event::QuestionResolved { question_id, .. } => {
                    slots.dismiss_request(hub_id, sid, question_id);
                }
                Event::SessionUpdated { session } if session.archived => {
                    slots.dismiss_session(hub_id, &session.id);
                }
                Event::TurnFinished {
                    ok, interrupted, ..
                } => {
                    if let Some(session_id) = sid {
                        slots.dismiss_session_decisions(hub_id, session_id, !*ok || *interrupted);
                    }
                }
                _ => {}
            }
        }
    }

    /// 首次请求互斥；不永久记住临时错误或授权状态，用户可在系统设置中随时改权。
    async fn ensure_authorized(&self) -> bool {
        let _guard = self.auth_lock.lock().await;
        let settings = mac_usernotifications::get_notification_settings()
            .await
            .map(|s| s.authorization_status);
        match authorization(settings, mac_usernotifications::request_auth).await {
            Ok(granted) => granted,
            Err(err) => {
                tracing::warn!("检查 macOS 系统通知权限失败: {err}");
                false
            }
        }
    }
}

#[cfg(target_os = "macos")]
async fn authorization<E>(
    settings: Result<mac_usernotifications::AuthorizationStatus, E>,
    request: impl AsyncFnOnce() -> Result<bool, E>,
) -> Result<bool, E> {
    use mac_usernotifications::AuthorizationStatus as Status;
    match settings? {
        Status::NotDetermined => request().await,
        Status::Authorized | Status::Provisional | Status::Ephemeral => Ok(true),
        _ => Ok(false),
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

    pub fn dismiss_session(&self, _hub_id: &str, _session_id: &str) {}

    pub fn dismiss_informational(&self) {}

    pub fn handle_events(&self, _hub_id: &str, _events: &[EventEnvelope]) {}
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

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn authorization_rechecks_errors_denials_and_changes_without_reprompting() {
        use mac_usernotifications::AuthorizationStatus as Status;
        let mut prompts = 0;
        for (status, expected) in [
            (Err(()), Err(())),
            (Ok(Status::NotDetermined), Err(())),
            (Ok(Status::NotDetermined), Ok(false)),
            (Ok(Status::Denied), Ok(false)),
            (Ok(Status::Authorized), Ok(true)),
            (Ok(Status::Denied), Ok(false)),
        ] {
            assert_eq!(
                super::authorization(status, async || {
                    prompts += 1;
                    if prompts == 1 { Err(()) } else { Ok(false) }
                })
                .await,
                expected
            );
        }
        assert_eq!(prompts, 2);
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
