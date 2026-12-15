//! 移动端系统通知薄适配层：事件决策、去重、补齐汇总与点击状态机均复用 `mesh_connector::notify::NotifyEngine`，
//! 此处仅封装 `tauri-plugin-notification` 展示与动作点击桥接。

use mesh_connector::notify::{NotificationPayload, NotifyEngine, NotifyTarget};
use std::sync::Arc;
use tauri::AppHandle;
use tauri_plugin_notification::{ActionPerformed, ActiveNotification, NotificationExt};

/// 插件同步等待原生回执。消费者串行等待阻塞池，保持发送顺序且只保留一个在途任务。
pub async fn deliver(
    app: AppHandle,
    engine: Arc<NotifyEngine>,
    payload: NotificationPayload,
    context: &'static str,
) {
    deliver_with(&engine, payload, move |id, payload| {
        show_notification(&app, id, payload, context)
    })
    .await;
}

async fn deliver_with(
    engine: &NotifyEngine,
    mut payload: NotificationPayload,
    show: impl FnOnce(Option<i32>, NotificationPayload) -> bool + Send + 'static,
) {
    let id = payload
        .target
        .take()
        .map(|target| engine.register_sent_target(target));
    let result = tokio::task::spawn_blocking(move || show(id, payload)).await;
    if !matches!(result, Ok(true))
        && let Some(id) = id
    {
        engine.unregister_sent_target(id);
    }
    if let Err(err) = result {
        tracing::warn!("移动端通知任务异常: {err}");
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
    match builder.show() {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!("移动端{context}: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_connector::notify::{NotifyTargetKind, TAP_ACTION_ID};
    use std::time::Duration;

    #[tokio::test]
    async fn plugin_runs_off_worker_and_failed_delivery_recycles_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = NotifyEngine::new();
        assert!(engine.take_pending().is_none());
        let worker = std::thread::current().id();
        for success in [false, true] {
            let target =
                NotifyTarget::hub_summary("h", NotifyTargetKind::Done).ok_or("缺少定位目标")?;
            let payload = NotificationPayload {
                title: "已完成".into(),
                body: String::new(),
                target: Some(target.clone()),
            };
            let (tx, rx) = tokio::sync::oneshot::channel();
            let deliver = deliver_with(&engine, payload, move |id, payload| {
                let _ = tx.send((std::thread::current().id(), id, payload.target));
                success
            });
            tokio::time::timeout(Duration::from_secs(2), deliver).await?;
            let (thread, id, extra) = rx.await?;
            assert_ne!(thread, worker);
            assert!(id.is_some() && extra.is_none());
            assert_eq!(
                engine.resolve_click(TAP_ACTION_ID, id, |_| true),
                success.then_some(target)
            );
        }
        Ok(())
    }
}
