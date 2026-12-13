//! 移动端系统通知薄适配层：事件决策、去重、补齐汇总与点击状态机均复用 `mesh_connector::notify::NotifyEngine`，
//! 此处仅封装 `tauri-plugin-notification` 展示与动作点击桥接。

use mesh_connector::notify::{NotificationPayload, NotifyEngine, NotifyTarget};
use tauri::AppHandle;
use tauri_plugin_notification::{ActionPerformed, ActiveNotification, NotificationExt};

/// 预登记安全通知 ID 并通过 Tauri 插件发送移动端系统通知；发送失败时自动回收槽位。
pub fn deliver(
    app: &AppHandle,
    engine: &NotifyEngine,
    payload: NotificationPayload,
    context: &str,
) {
    let notif_id = payload
        .target
        .as_ref()
        .map(|target| engine.register_sent_target(target.clone()));
    if !show_notification(app, notif_id, payload, context)
        && let Some(id) = notif_id
    {
        engine.unregister_sent_target(id);
    }
}

/// 将 Tauri 插件上报的点击动作交由共享通知引擎按进程内登记表核验与路由。
pub fn handle_action_performed<F>(
    engine: &NotifyEngine,
    performed: &ActionPerformed,
    has_hub: F,
) -> Option<NotifyTarget>
where
    F: Fn(&str) -> bool,
{
    let notif_id = performed.notification().map(ActiveNotification::id);
    engine.resolve_click(performed.action_id(), notif_id, has_hub)
}

fn show_notification(
    app: &AppHandle,
    notif_id: Option<i32>,
    payload: NotificationPayload,
    context: &str,
) -> bool {
    let mut builder = app
        .notification()
        .builder()
        .title(payload.title)
        .body(payload.body)
        .auto_cancel();
    if let Some(id) = notif_id {
        builder = builder.id(id);
    }
    if let Some(ref target) = payload.target {
        for (key, value) in target.extra_entries() {
            builder = builder.extra(key, value);
        }
    }
    match builder.show() {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!("移动端{context}: {err}");
            false
        }
    }
}
