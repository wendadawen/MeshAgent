//! 托管浏览器 CDP 实时事件监听（新建/变更/销毁同步与零标签/空闲自动退出驱动）。

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

use super::{CdpSocket, WebPreviewManager, now_millis};

const INFO_NOTIFY_DEBOUNCE: Duration = Duration::from_millis(250);
const REAPER_MAX_SLEEP_MS: u64 = 30_000;

pub(super) struct MonitorRunner {
    pub(super) endpoint: String,
    pub(super) mgr: WebPreviewManager,
    pub(super) live_pages: HashSet<String>,
    pub(super) last_info_notify: Option<Instant>,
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

    pub(super) async fn run(mut self, mut ws: CdpSocket) {
        loop {
            let sleep_for = self.next_reaper_sleep();
            tokio::select! {
                msg = ws.next() => match msg {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(event) = serde_json::from_str::<Value>(&text) {
                            self.handle_event(&event, false).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        self.mgr.handle_browser_exited(&self.endpoint).await;
                        break;
                    }
                    Some(Ok(_)) => {}
                },
                _ = self.mgr.reaper_wake.notified() => {
                    if self.mgr.maybe_auto_shutdown(&self.endpoint).await { break; }
                }
                _ = tokio::time::sleep(sleep_for) => {
                    if self.mgr.maybe_auto_shutdown(&self.endpoint).await { break; }
                }
            }
        }
    }

    pub(super) async fn handle_event(&mut self, event: &Value, initial: bool) {
        let (Some(method), Some(params)) = (
            event.get("method").and_then(Value::as_str),
            event.get("params"),
        ) else {
            return;
        };
        match method {
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let Some(id) = page_target_id(params) else {
                    return;
                };
                self.live_pages.insert(id.to_owned());
                self.mgr.zero_tab_since_ms.store(0, Ordering::Relaxed);
                if initial {
                    return;
                }
                if method == "Target.targetCreated" {
                    self.mgr.touch_activity();
                    self.mgr.notify_targets_changed(Some(id.to_owned()));
                } else {
                    let now = Instant::now();
                    if self
                        .last_info_notify
                        .is_none_or(|t| now.duration_since(t) >= INFO_NOTIFY_DEBOUNCE)
                    {
                        self.last_info_notify = Some(now);
                        self.mgr.notify_targets_changed(None);
                    }
                }
            }
            "Target.targetDestroyed" => {
                let Some(id) = params.get("targetId").and_then(Value::as_str) else {
                    return;
                };
                self.mgr
                    .quota
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_tab(id);
                if self.live_pages.remove(id) {
                    self.mgr.detach_target_streams(id).await;
                    self.mgr.notify_targets_changed(None);
                    if self.live_pages.is_empty() {
                        self.mgr.arm_zero_tab_timer();
                    }
                }
            }
            _ => {}
        }
    }
}

fn page_target_id(params: &Value) -> Option<&str> {
    let target = params
        .get("targetInfo")
        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))?;
    target
        .get("targetId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}
