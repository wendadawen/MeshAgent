//! 托管浏览器 CDP 实时事件监听（新建/变更/销毁同步与零标签/空闲自动退出驱动）。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use super::{CdpSocket, WebPreviewManager, now_millis};
use crate::workspace::web_control::is_blank_tab_url;

const INFO_NOTIFY_DEBOUNCE: Duration = Duration::from_millis(250);
const REAPER_MAX_SLEEP_MS: u64 = 30_000;

struct PageTargetInfo<'a> {
    id: &'a str,
    url: &'a str,
    opener_id: Option<&'a str>,
    browser_context_id: Option<&'a str>,
}

pub(super) struct MonitorRunner {
    pub(super) endpoint: String,
    pub(super) mgr: WebPreviewManager,
    pub(super) live_pages: HashSet<String>,
    pub(super) last_info_notify: HashMap<String, Instant>,
    pub(super) dirty_info_owners: HashMap<String, Instant>,
}

impl MonitorRunner {
    fn next_reaper_sleep(&self) -> Duration {
        let zero_since = self.mgr.zero_tab_since_ms.load(Ordering::Relaxed);
        let zero_grace = self.mgr.zero_tab_grace_ms.load(Ordering::Relaxed);
        let idle_limit = self.mgr.idle_shutdown_ms.load(Ordering::Relaxed);
        let mut ms = REAPER_MAX_SLEEP_MS;
        if zero_since > 0 {
            let elapsed = now_millis().saturating_sub(zero_since);
            ms = ms.min(zero_grace.saturating_sub(elapsed).max(25));
        }
        if idle_limit > 0 {
            let elapsed =
                now_millis().saturating_sub(self.mgr.last_activity_ms.load(Ordering::Relaxed));
            ms = ms.min(idle_limit.saturating_sub(elapsed).max(25));
        }
        Duration::from_millis(ms)
    }

    fn next_dirty_flush_deadline(&self) -> Option<Instant> {
        self.dirty_info_owners.values().copied().min()
    }

    /// 尾沿刷新节流窗口内被合并的脏会话通知，避免最终标题或 URL 变更被前沿节流吞掉。
    fn flush_due_info_owners(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .dirty_info_owners
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(owner, _)| owner.clone())
            .collect();
        for owner in due {
            self.dirty_info_owners.remove(&owner);
            self.last_info_notify.insert(owner.clone(), now);
            self.mgr.notify_targets_changed_for_owner(&owner, None);
        }
        if self.last_info_notify.len() > 128 {
            self.last_info_notify
                .retain(|_, ts| now.saturating_duration_since(*ts) < INFO_NOTIFY_DEBOUNCE);
        }
    }

    pub(super) async fn run(mut self, mut ws: CdpSocket) {
        loop {
            let sleep_for = self.next_reaper_sleep();
            let dirty_deadline = self.next_dirty_flush_deadline();
            tokio::select! {
                msg = ws.next() => match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(event) = serde_json::from_str::<Value>(&text) {
                            self.handle_event(&event, false, false).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        self.mgr.handle_browser_exited(&self.endpoint).await;
                        break;
                    }
                    Some(Ok(_)) => {}
                },
                _ = async {
                    match dirty_deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.flush_due_info_owners();
                }
                _ = self.mgr.reaper_wake.notified() => {
                    if self.mgr.maybe_auto_shutdown(&self.endpoint).await { break; }
                }
                _ = tokio::time::sleep(sleep_for) => {
                    if self.mgr.maybe_auto_shutdown(&self.endpoint).await { break; }
                }
            }
        }
    }

    pub(super) async fn handle_event(
        &mut self,
        event: &Value,
        initial: bool,
        mark_initial_blanks: bool,
    ) {
        let (Some(method), Some(params)) = (
            event.get("method").and_then(Value::as_str),
            event.get("params"),
        ) else {
            return;
        };
        match method {
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let Some(info) = page_target_info(params) else {
                    return;
                };
                self.live_pages.insert(info.id.to_owned());
                let owner = {
                    let mut quota = crate::util::lock_unpoisoned(&self.mgr.quota);
                    if let Some(existing) = quota.owner_of(info.id).filter(|s| !s.is_empty()) {
                        Some(existing.to_owned())
                    } else if let Some(opener) = info.opener_id
                        && let Some(inherited) =
                            quota.try_inherit_owner(info.id, opener, now_millis())
                    {
                        Some(inherited)
                    } else if let Some(ctx_id) = info.browser_context_id
                        && let Some(inherited) =
                            quota.try_inherit_owner_by_context(info.id, ctx_id, now_millis())
                    {
                        Some(inherited)
                    } else {
                        if initial && mark_initial_blanks && is_blank_tab_url(info.url) {
                            quota.mark_boot_blank_id(info.id);
                        }
                        None
                    }
                };
                // 仅对明确归属某会话的页面清除零标签倒计时并定向广播；冷启动空白页、探活页或并发在途未认领页绝不跨会话广播。
                let Some(owner) = owner else {
                    return;
                };
                self.mgr.zero_tab_since_ms.store(0, Ordering::Relaxed);
                if initial {
                    return;
                }
                if method == "Target.targetCreated" {
                    self.mgr.touch_activity();
                    self.dirty_info_owners.remove(&owner);
                    self.mgr
                        .notify_targets_changed_for_owner(&owner, Some(info.id.to_owned()));
                } else {
                    let now = Instant::now();
                    if let Some(&last) = self.last_info_notify.get(&owner)
                        && now.saturating_duration_since(last) < INFO_NOTIFY_DEBOUNCE
                    {
                        self.dirty_info_owners
                            .entry(owner)
                            .or_insert(last + INFO_NOTIFY_DEBOUNCE);
                    } else {
                        self.dirty_info_owners.remove(&owner);
                        self.last_info_notify.insert(owner.clone(), now);
                        self.mgr.notify_targets_changed_for_owner(&owner, None);
                    }
                }
            }
            "Target.targetDestroyed" => {
                let Some(id) = params.get("targetId").and_then(Value::as_str) else {
                    return;
                };
                let was_live = self.live_pages.remove(id);
                let (owner, has_remaining_real) = {
                    let mut quota = crate::util::lock_unpoisoned(&self.mgr.quota);
                    let owner = quota.remove_tab_returning_owner(id);
                    let has_real = self
                        .live_pages
                        .iter()
                        .any(|tid| !quota.is_unowned_boot_blank(tid));
                    (owner, has_real)
                };
                if !was_live && owner.is_none() {
                    return;
                }
                self.mgr.detach_target_streams(id).await;
                if let Some(owner) = owner {
                    self.dirty_info_owners.remove(&owner);
                    self.mgr.notify_targets_changed_for_owner(&owner, None);
                }
                if !has_remaining_real {
                    self.mgr.arm_zero_tab_timer();
                }
            }
            _ => {}
        }
    }
}

fn page_target_info(params: &Value) -> Option<PageTargetInfo<'_>> {
    let target = params
        .get("targetInfo")
        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))?;
    let id = target
        .get("targetId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let url = target
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("about:blank");
    let opener_id = target
        .get("openerId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let browser_context_id = target
        .get("browserContextId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    Some(PageTargetInfo {
        id,
        url,
        opener_id,
        browser_context_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mesh_protocol::Event;
    use serde_json::json;
    use tokio::sync::broadcast;

    #[tokio::test(start_paused = true)]
    async fn target_info_debounce_flushes_trailing_update_and_claims_noopener_by_context() {
        let dir = std::env::temp_dir().join(format!("mesh-mon-{}", uuid::Uuid::new_v4()));
        let (tx, mut rx) = broadcast::channel(16);
        let mgr = WebPreviewManager::new(dir.clone(), tx);
        mgr.record_browser_context_owner("ctx-a", "sess-a");

        let mut runner = MonitorRunner {
            endpoint: "ws://127.0.0.1:9222/devtools/browser/test".into(),
            mgr: mgr.clone(),
            live_pages: HashSet::new(),
            last_info_notify: HashMap::new(),
            dirty_info_owners: HashMap::new(),
        };

        // 1. noopener 弹窗无 openerId，仅凭 browserContextId 继承归属并定向通知 sess-a。
        runner
            .handle_event(
                &json!({
                    "method": "Target.targetCreated",
                    "params": {
                        "targetInfo": {
                            "targetId": "t-noopener",
                            "type": "page",
                            "url": "https://popup.test",
                            "browserContextId": "ctx-a"
                        }
                    }
                }),
                false,
                false,
            )
            .await;
        assert!(mgr.is_target_strictly_owned_by("t-noopener", "sess-a"));
        let created = rx.try_recv().expect("created event");
        assert!(matches!(
            created.event,
            Event::WebTargetsChanged {
                ref owner_id,
                active_target_id: Some(ref tid)
            } if owner_id == "sess-a" && tid == "t-noopener"
        ));

        // 2. 250ms 内连续两次 targetInfoChanged：首次前沿立即推送，第二次记脏并在尾沿到期后补发。
        let info_ev = json!({
            "method": "Target.targetInfoChanged",
            "params": {
                "targetInfo": {
                    "targetId": "t-noopener",
                    "type": "page",
                    "url": "https://popup.test/final",
                    "browserContextId": "ctx-a"
                }
            }
        });
        runner.handle_event(&info_ev, false, false).await;
        assert!(rx.try_recv().is_ok(), "前沿变更应立即推送");

        tokio::time::advance(Duration::from_millis(50)).await;
        runner.handle_event(&info_ev, false, false).await;
        assert!(rx.try_recv().is_err(), "节流窗内第二次变更应合并等待尾沿");
        assert!(runner.next_dirty_flush_deadline().is_some());

        tokio::time::advance(INFO_NOTIFY_DEBOUNCE).await;
        runner.flush_due_info_owners();
        let trailing = rx.try_recv().expect("尾沿刷新必须补发最终标题/URL 变更");
        assert!(matches!(
            trailing.event,
            Event::WebTargetsChanged {
                ref owner_id,
                active_target_id: None
            } if owner_id == "sess-a"
        ));
        assert!(runner.next_dirty_flush_deadline().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
