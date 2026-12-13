//! 桌面端系统通知薄适配层：仅负责 Tauri 插件发通知与点击载荷解析，校验与单槽状态机统一复用 `mesh-connector`。

use mesh_connector::notify::{EXTRA_TARGET_KEY, TAP_ACTION_ID};
pub use mesh_connector::notify::{NotificationRelay, NotifyTarget};
use tauri::AppHandle;
use tauri_plugin_notification::{ActionPerformed, NotificationExt};

/// 以 MeshAgent 身份发送桌面系统通知；可选携带已清洗的白名单定位目标，非法目标自动退化为普通通知。
pub fn show(app: &AppHandle, title: String, body: String, target: Option<NotifyTarget>) {
    let mut builder = app.notification().builder().title(title).body(body);
    if let Some(value) = target.and_then(NotifyTarget::into_extra_value) {
        builder = builder.extra(EXTRA_TARGET_KEY, value);
    }
    if let Err(err) = builder.show() {
        tracing::warn!("系统通知发送失败: {err}");
    }
}

/// 解析插件点击动作：仅放行 `"tap"`，且只读 `extra[EXTRA_TARGET_KEY]` 白名单字段。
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
    use mesh_connector::notify::NotifyTargetKind;
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_tap_keeps_only_whitelisted_ids_and_ignores_non_tap_actions()
    -> Result<(), Box<dyn std::error::Error>> {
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
