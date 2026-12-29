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

#[cfg(test)]
async fn deliver_if_not_active<F, Fut>(
    engine: &NotifyEngine,
    active_session: &ActiveSessionTracker,
    payload: NotificationPayload,
    on_evict: impl FnOnce(Vec<i32>),
    show: F,
) -> bool
where
    F: FnOnce(Option<i32>, NotificationPayload) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if active_session.is_active(payload.target.as_ref()) {
        tracing::debug!("命中前台正在查看的会话，已静默移动端系统通知");
        return false;
    }
    deliver_with(engine, payload, on_evict, show).await
}

#[cfg(test)]
fn filter_registered_target(
    registered: Option<(i32, Vec<i32>)>,
    on_evict: impl FnOnce(Vec<i32>),
) -> Option<i32> {
    let (id, evicted) = registered?;
    if !evicted.is_empty() {
        on_evict(evicted);
    }
    if id < FIRST_NOTIFICATION_ID {
        tracing::debug!(id, "跳过非法移动端通知 ID");
        return None;
    }
    Some(id)
}

#[cfg(test)]
async fn deliver_with<F, Fut>(
    engine: &NotifyEngine,
    mut payload: NotificationPayload,
    on_evict: impl FnOnce(Vec<i32>),
    show: F,
) -> bool
where
    F: FnOnce(Option<i32>, NotificationPayload) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let id = match payload.target.take() {
        Some(target) => {
            match filter_registered_target(engine.register_sent_target(target), on_evict) {
                Some(id) => Some(id),
                None => {
                    tracing::debug!("汇总目标关联请求已清空或通知 ID 非法，跳过移动端通知弹窗");
                    return false;
                }
            }
        }
        None => None,
    };
    let ok = show(id, payload).await;
    if !ok && let Some(id) = id {
        engine.unregister_sent_target(id);
    }
    ok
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
        .group(ALERT_GROUP_ID)
        .auto_cancel();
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
            let deliver = deliver_with(
                &engine,
                payload,
                |_| {},
                move |id, payload| async move {
                    let id_tx = tx;
                    tokio::task::spawn_blocking(move || {
                        let _ = id_tx.send((std::thread::current().id(), id, payload.target));
                        success
                    })
                    .await
                    .unwrap_or(false)
                },
            );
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

    #[tokio::test]
    async fn active_session_silences_only_matching_foreground_notifications()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = NotifyEngine::new();
        let active = ActiveSessionTracker::default();
        active.set(Some("hub-1"), Some("sess-a"));

        let same = NotificationPayload {
            title: "完成".into(),
            body: String::new(),
            target: NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None),
        };
        let shown =
            deliver_if_not_active(&engine, &active, same, |_| {}, |_, _| async { true }).await;
        assert!(!shown, "同 Hub 同会话前台查看时应静默系统通知");

        // 其他会话或跨 Hub 同名会话仍须正常弹出。
        let other_sess = NotificationPayload {
            title: "审批".into(),
            body: String::new(),
            target: NotifyTarget::new(
                "hub-1",
                Some("sess-b"),
                NotifyTargetKind::Approval,
                None,
                Some("ap-1"),
            ),
        };
        assert!(
            deliver_if_not_active(&engine, &active, other_sess, |_| {}, |_, _| async { true })
                .await
        );

        let other_hub = NotificationPayload {
            title: "完成".into(),
            body: String::new(),
            target: NotifyTarget::new("hub-2", Some("sess-a"), NotifyTargetKind::Done, None, None),
        };
        assert!(
            deliver_if_not_active(&engine, &active, other_hub, |_| {}, |_, _| async { true }).await
        );

        // Hub 级汇总通知没有 session_id，不被单会话聚焦静默。
        let summary = NotificationPayload {
            title: "汇总".into(),
            body: String::new(),
            target: NotifyTarget::hub_summary("hub-1", NotifyTargetKind::Done),
        };
        assert!(
            deliver_if_not_active(&engine, &active, summary, |_| {}, |_, _| async { true }).await
        );

        // 切到后台或清空后恢复弹出。
        active.set(None, None);
        let resumed = NotificationPayload {
            title: "完成".into(),
            body: String::new(),
            target: NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None),
        };
        assert!(
            deliver_if_not_active(&engine, &active, resumed, |_| {}, |_, _| async { true }).await
        );

        // clear_hub 仅清除对应 Hub 的聚焦状态。
        active.set(Some("hub-1"), Some("sess-a"));
        active.clear_hub("hub-2");
        assert!(active.is_active(
            NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None).as_ref()
        ));
        active.clear_hub("hub-1");
        assert!(!active.is_active(
            NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None).as_ref()
        ));

        // 切入后台或失焦后，即便 WebView 未及时清空会话，原生聚焦守卫也必须放行通知。
        active.set(Some("hub-1"), Some("sess-a"));
        active.set_focused(false);
        let bg_payload = NotificationPayload {
            title: "审批".into(),
            body: String::new(),
            target: NotifyTarget::new(
                "hub-1",
                Some("sess-a"),
                NotifyTargetKind::Approval,
                None,
                Some("ap-2"),
            ),
        };
        assert!(
            deliver_if_not_active(&engine, &active, bg_payload, |_| {}, |_, _| async { true })
                .await,
            "失焦或挂起后不得静默系统通知"
        );
        // 分屏/弹窗场景下 Resumed 晚于 Focused(false) 到达，不得覆盖失焦标记造成假沉默。
        active.set_resumed(true);
        assert!(
            !active.is_active(
                NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None)
                    .as_ref()
            ),
            "无焦点时迟到的 Resumed 不得误静默通知"
        );
        // 失焦期间前端迟到 set() 不得绕过原生聚焦守卫。
        active.set(Some("hub-1"), Some("sess-a"));
        assert!(!active.is_active(
            NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None).as_ref()
        ));
        // 恢复焦点但处于 Suspended 挂起态时仍不得静默通知。
        active.set_focused(true);
        active.set_resumed(false);
        assert!(!active.is_active(
            NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None).as_ref()
        ));
        // 仅当 resumed 与 focused 同时为 true 时恢复静默同会话通知。
        active.set_resumed(true);
        assert!(active.is_active(
            NotifyTarget::new("hub-1", Some("sess-a"), NotifyTargetKind::Done, None, None).as_ref()
        ));
        Ok(())
    }

    #[test]
    fn recreate_after_destroy_without_first_resumed_restores_suppression_on_focus() {
        let active = ActiveSessionTracker::default();
        active.set(Some("hub-1"), Some("sess-a"));
        // 模拟 WindowEvent::Destroyed：保留 resumed=true，同时清空 focused 与会话。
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
        // 模拟保活重建 Activity 后 tao 吞掉首次 Resumed，仅收到 Focused(true) 与前端重报会话。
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

    #[test]
    fn filter_registered_target_skips_empty_summary_and_invalid_ids() {
        let mut evicted_seen = Vec::new();
        assert_eq!(filter_registered_target(None, |e| evicted_seen = e), None);
        assert!(evicted_seen.is_empty());
        assert_eq!(
            filter_registered_target(Some((0, Vec::new())), |e| evicted_seen = e),
            None
        );
        assert_eq!(
            filter_registered_target(
                Some((FIRST_NOTIFICATION_ID - 1, vec![FIRST_NOTIFICATION_ID])),
                |e| evicted_seen = e,
            ),
            None
        );
        assert_eq!(evicted_seen, vec![FIRST_NOTIFICATION_ID]);
        evicted_seen.clear();
        assert_eq!(
            filter_registered_target(
                Some((FIRST_NOTIFICATION_ID, vec![FIRST_NOTIFICATION_ID + 1])),
                |e| evicted_seen = e,
            ),
            Some(FIRST_NOTIFICATION_ID)
        );
        assert_eq!(evicted_seen, vec![FIRST_NOTIFICATION_ID + 1]);
    }
}
