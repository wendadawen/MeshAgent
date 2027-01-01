//! 移动端系统通知薄适配层：事件决策、去重、补齐汇总与点击状态机均复用 `mesh_connector::notify::NotifyEngine`，
//! 此处仅封装 `tauri-plugin-notification` 展示与动作点击桥接。

use mesh_connector::notify::{
    FIRST_NOTIFICATION_ID, NotificationPayload, NotifyEngine, NotifyTarget,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::{ActionPerformed, ActiveNotification, NotificationExt};

#[path = "notify_queue.rs"]
mod queue;
pub use queue::MobileNotifyQueue;

const ALERT_GROUP_ID: &str = "meshagent_alerts";
#[cfg(target_os = "android")]
const ALERT_SILENT_CHANNEL_ID: &str = "meshagent_alerts_silent";
#[cfg(target_os = "android")]
static SILENT_CHANNEL_READY: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "android")]
fn ensure_silent_channel(app: &AppHandle) -> bool {
    if SILENT_CHANNEL_READY.load(Ordering::Acquire) {
        return true;
    }
    let channel =
        tauri_plugin_notification::Channel::builder(ALERT_SILENT_CHANNEL_ID, "通知静默更新")
            .importance(tauri_plugin_notification::Importance::Low)
            .vibration(false)
            .lights(false)
            .build();
    match app.notification().create_channel(channel) {
        Ok(()) => {
            SILENT_CHANNEL_READY.store(true, Ordering::Release);
            true
        }
        Err(err) => {
            tracing::warn!("创建 Android 静默通知渠道失败，跳过汇总刷新以避免重复响铃: {err}");
            false
        }
    }
}

/// 跟踪移动端前台正在直视的 `(hub_id, session_id)` 与原生窗口生命周期/焦点双态，用于静默同会话系统通知弹窗。
pub struct ActiveSessionTracker {
    current: Mutex<Option<(String, String)>>,
    resumed: AtomicBool,
    focused: AtomicBool,
}

impl Default for ActiveSessionTracker {
    fn default() -> Self {
        Self {
            current: Mutex::new(None),
            // 首次冷启动由系统直接进入前台且 Android 忽略首次 Resumed，默认双态均置为 true；
            // 未调用 set() 前 current 为 None，不会误静默任何后台启动通知。
            resumed: AtomicBool::new(true),
            focused: AtomicBool::new(true),
        }
    }
}

impl ActiveSessionTracker {
    /// 由 `WindowEvent::Focused` 更新窗口焦点态。
    pub fn set_focused(&self, focused: bool) {
        self.focused.store(focused, Ordering::Release);
    }

    /// 由 `WindowEvent::Resumed` / `Suspended` 更新前台生命周期态（不覆盖失焦标记）。
    pub fn set_resumed(&self, resumed: bool) {
        self.resumed.store(resumed, Ordering::Release);
    }

    /// 同步前台正在查看的会话；任一参数为空或仅含空白时清空为未聚焦状态。
    pub fn set(&self, hub_id: Option<&str>, session_id: Option<&str>) {
        let next = match (hub_id.map(str::trim), session_id.map(str::trim)) {
            (Some(h), Some(s)) if !h.is_empty() && !s.is_empty() => {
                Some((h.to_owned(), s.to_owned()))
            }
            _ => None,
        };
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }

    /// 窗口当前是否同时处于前台 `resumed` 且持有焦点 `focused`。
    pub fn is_foreground(&self) -> bool {
        self.resumed.load(Ordering::Acquire) && self.focused.load(Ordering::Acquire)
    }

    /// 返回当前登记的前台会话 `(hub_id, session_id)`。
    pub fn current(&self) -> Option<(String, String)> {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 仅当窗口处于前台 `resumed` 且持有焦点 `focused` 时，才静默同 `(hub_id, session_id)` 系统通知。
    pub fn is_active(&self, target: Option<&NotifyTarget>) -> bool {
        if !self.is_foreground() {
            return false;
        }
        let Some(target) = target else {
            return false;
        };
        let Some(session_id) = target.session_id.as_deref() else {
            return false;
        };
        let guard = self.current.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .is_some_and(|(hub, sid)| hub == &target.hub_id && sid == session_id)
    }

    /// 移除指定 Hub 时同步清除匹配的前台聚焦记录。
    pub fn clear_hub(&self, hub_id: &str) {
        let mut guard = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|(hub, _)| hub == hub_id) {
            *guard = None;
        }
    }

    /// 页面重载或窗口销毁时立即清空，避免误静默后续后台通知。
    pub fn clear(&self) {
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// 过滤允许撤回或清理的告警通知 ID：严格只放行 `>= FIRST_NOTIFICATION_ID` 并去重排序，绝不误伤保活服务通知。
fn filter_alert_ids(ids: impl IntoIterator<Item = i32>) -> Vec<i32> {
    let mut filtered: Vec<i32> = ids
        .into_iter()
        .filter(|&id| id >= FIRST_NOTIFICATION_ID)
        .collect();
    filtered.sort_unstable();
    filtered.dedup();
    filtered
}

/// 按通知 ID 精准撤回移动端通知栏中的过期提醒；严格只放行 `>= FIRST_NOTIFICATION_ID` 且非空，绝不误伤保活服务通知。
pub fn cancel_ids(app: &AppHandle, ids: Vec<i32>) {
    let ids = filter_alert_ids(ids);
    if ids.is_empty() {
        return;
    }
    if let Some(queue) = app.try_state::<MobileNotifyQueue>() {
        queue.enqueue_remove(ids);
        return;
    }
    tracing::warn!("移动端通知串行队列尚未初始化，跳过撤回请求");
}

/// 原地刷新剩余待决数量变化的 `hub_summary` 通知卡片（仅放行 `>= FIRST_NOTIFICATION_ID`）。
pub fn refresh_summaries(app: &AppHandle, updates: Vec<(i32, NotificationPayload)>) {
    let updates: Vec<(i32, NotificationPayload)> = updates
        .into_iter()
        .filter(|(id, _)| *id >= FIRST_NOTIFICATION_ID)
        .collect();
    if updates.is_empty() {
        return;
    }
    if let Some(queue) = app.try_state::<MobileNotifyQueue>() {
        queue.enqueue_refresh(updates);
        return;
    }
    tracing::warn!("移动端通知串行队列尚未初始化，跳过汇总刷新");
}

/// 应用冷启动时清理上一次进程遗留的旧提醒通知（仅清 `id >= FIRST_NOTIFICATION_ID`，绝不触碰前台保活条）。
pub fn purge_stale_alerts(app: &AppHandle) {
    #[cfg(target_os = "ios")]
    {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || {
                let active = match app.notification().active() {
                    Ok(active) => active,
                    Err(err) => {
                        tracing::debug!("读取移动端遗留提醒通知失败: {err}");
                        return;
                    }
                };
                let stale = filter_alert_ids(active.into_iter().map(|item| item.id()));
                if stale.is_empty() {
                    return;
                }
                cancel_ids(&app, stale);
            })
            .await;
        });
    }
    #[cfg(target_os = "android")]
    {
        // Android 端 tauri-plugin-notification 2.8.1 的 getActive() 会将非字符串 extra 序列化为 null，
        // 与 Rust ActiveNotification(HashMap<String, String>) 冲突导致 100% 反序列化失败；
        // 冷启动清理已下沉至 MainActivity.onCreate() 直接经 NotificationManager 执行。
        let _ = app;
    }
    #[cfg(not(mobile))]
    let _ = app;
}

/// 将展示请求直接交由有界串行队列执行（异步直入队，消除外层 `spawn_blocking` 跳板与超车竞态）。
pub async fn deliver(
    app: AppHandle,
    engine: Arc<NotifyEngine>,
    active_session: Arc<ActiveSessionTracker>,
    payload: NotificationPayload,
    context: &'static str,
) {
    if active_session.is_active(payload.target.as_ref()) {
        tracing::debug!("命中前台正在查看的会话，已静默移动端系统通知");
        return;
    }
    let Some(queue) = app.try_state::<MobileNotifyQueue>() else {
        tracing::warn!("移动端通知串行队列尚未初始化，跳过通知弹窗");
        return;
    };
    let _ = queue.inner().deliver_async(&engine, payload, context).await;
}

/// 首次创建 Activity 时交接的只有点击 ID。前端就绪前由引擎保管核验过的导航目标。
pub fn load_engine(dir: &std::path::Path, has_hub: impl Fn(&str) -> bool) -> NotifyEngine {
    let engine = NotifyEngine::in_app_dir(dir);
    let tap = dir.join("notify-launch-id");
    if let Ok(raw) = std::fs::read_to_string(&tap) {
        let _ = std::fs::remove_file(&tap);
        if let Ok(id) = raw.trim().parse::<i32>() {
            let _ = engine.resolve_click(mesh_connector::notify::TAP_ACTION_ID, Some(id), has_hub);
        }
    }
    engine
}

/// 将插件点击交由共享通知引擎按已发登记核验与路由。
pub fn handle_action_performed<F>(
    queue: &MobileNotifyQueue,
    engine: &NotifyEngine,
    performed: &ActionPerformed,
    has_hub: F,
) -> Option<NotifyTarget>
where
    F: Fn(&str) -> bool,
{
    if performed.action_id() != mesh_connector::notify::TAP_ACTION_ID {
        return None;
    }
    let id = performed.notification().map(ActiveNotification::id)?;
    queue.consume_click(engine, id, has_hub)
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
        .group(ALERT_GROUP_ID)
        .auto_cancel();
    if payload.silent {
        #[cfg(target_os = "android")]
        {
            // Android tauri-plugin-notification 触发 notify 前会先 cancel 旧 ID 令 setOnlyAlertOnce 失效，
            // 汇总减量刷新必须切至 Low 重要度静默渠道，避免点进会话或解决单条时同一张通知再响一次。
            if !ensure_silent_channel(app) {
                return true;
            }
            builder = builder.channel_id(ALERT_SILENT_CHANNEL_ID);
        }
    }
    if let Some(id) = notif_id {
        if id < FIRST_NOTIFICATION_ID {
            tracing::debug!(id, "跳过非法移动端通知 ID");
            return false;
        }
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
    use mesh_connector::notify::NotifyTargetKind;

    #[test]
    fn cold_start_claims_launch_id_before_webview() {
        let dir = std::env::temp_dir().join(format!("mesh-mobile-tap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let launch = dir.join("notify-launch-id");
        let target =
            NotifyTarget::new("h", Some("s"), NotifyTargetKind::Done, Some("t"), None).unwrap();
        for paired in [true, false] {
            let first = load_engine(&dir, |_| true);
            let (id, _) = first.register_sent_target(target.clone()).unwrap();
            first.confirm_display(id);
            std::fs::write(&launch, id.to_string()).unwrap();
            drop(first);
            let next = load_engine(&dir, |hub| paired && hub == "h");
            assert!(!launch.exists());
            assert_eq!(next.take_pending(), paired.then(|| target.clone()));
            assert!(next.take_pending().is_none());
            assert!(next.resolve_click("tap", Some(id), |_| true).is_none());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn active_session_silences_only_matching_foreground_notifications() {
        let active = ActiveSessionTracker::default();
        active.set(Some("hub-1"), Some("sess-a"));

        let target = |hub: &str, sid: Option<&str>, kind: NotifyTargetKind| {
            NotifyTarget::new(hub, sid, kind, None, None)
        };
        assert!(active.is_active(target("hub-1", Some("sess-a"), NotifyTargetKind::Done).as_ref()));
        assert!(
            !active.is_active(target("hub-1", Some("sess-b"), NotifyTargetKind::Approval).as_ref())
        );
        assert!(
            !active.is_active(target("hub-2", Some("sess-a"), NotifyTargetKind::Done).as_ref())
        );
        assert!(
            !active.is_active(NotifyTarget::hub_summary("hub-1", NotifyTargetKind::Done).as_ref())
        );

        active.set(None, None);
        assert!(
            !active.is_active(target("hub-1", Some("sess-a"), NotifyTargetKind::Done).as_ref())
        );

        active.set(Some("hub-1"), Some("sess-a"));
        active.clear_hub("hub-2");
        assert!(active.is_active(target("hub-1", Some("sess-a"), NotifyTargetKind::Done).as_ref()));
        active.clear_hub("hub-1");
        assert!(
            !active.is_active(target("hub-1", Some("sess-a"), NotifyTargetKind::Done).as_ref())
        );

        active.set(Some("hub-1"), Some("sess-a"));
        active.set_focused(false);
        assert!(
            !active.is_active(target("hub-1", Some("sess-a"), NotifyTargetKind::Approval).as_ref())
        );
        active.set_resumed(true);
        assert!(
            !active.is_active(target("hub-1", Some("sess-a"), NotifyTargetKind::Done).as_ref())
        );
        active.set_focused(true);
        active.set_resumed(false);
        assert!(
            !active.is_active(target("hub-1", Some("sess-a"), NotifyTargetKind::Done).as_ref())
        );
        active.set_resumed(true);
        assert!(active.is_active(target("hub-1", Some("sess-a"), NotifyTargetKind::Done).as_ref()));
    }

    #[test]
    fn recreate_after_destroy_without_first_resumed_restores_suppression_on_focus() {
        let active = ActiveSessionTracker::default();
        active.set(Some("hub-1"), Some("sess-a"));
        active.set_resumed(true);
        active.set_focused(false);
        active.clear();
        assert!(
            !active.is_active(
                NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None)
                    .as_ref()
            ),
            "销毁后无焦点且会话已清空，不得误静默通知"
        );
        active.set_focused(true);
        active.set(Some("hub-1"), Some("sess-a"));
        assert!(
            active.is_active(
                NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None)
                    .as_ref()
            ),
            "销毁后重建无首次 Resumed 仅收 Focused(true) 应恢复前台静默"
        );
    }

    #[test]
    fn filter_alert_ids_drops_keepalive_and_dedups() {
        assert_eq!(
            filter_alert_ids([
                -1,
                0,
                41_001,
                FIRST_NOTIFICATION_ID - 1,
                FIRST_NOTIFICATION_ID + 2,
                FIRST_NOTIFICATION_ID,
                FIRST_NOTIFICATION_ID + 2,
            ]),
            vec![FIRST_NOTIFICATION_ID, FIRST_NOTIFICATION_ID + 2]
        );
        assert!(filter_alert_ids([1, 41_001, FIRST_NOTIFICATION_ID - 1]).is_empty());
    }
}
