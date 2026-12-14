//! 归档先撤权，再按浏览器实例清理。网络失败只推迟清理，不能让旧页重新进入恢复队列。

use std::time::Duration;

use super::{WebPreviewManager, detach_matching};
use crate::workspace::web_browser::{cdp_close_tab, probe_cdp_info};
use crate::workspace::web_http::{PROBE_TIMEOUT, cdp_http_request, normalize_loopback_ws_url};
use tokio_tungstenite::tungstenite::http::Uri;

#[derive(serde::Deserialize)]
struct TargetId {
    id: String,
}

fn browser_endpoint_port(endpoint: &str) -> Option<u16> {
    let uri = normalize_loopback_ws_url(endpoint)
        .ok()?
        .parse::<Uri>()
        .ok()?;
    if !uri.path().starts_with("/devtools/browser/") {
        return None;
    }
    uri.port_u16().filter(|&port| port > 0)
}

impl WebPreviewManager {
    pub(in crate::workspace) async fn owner_generation(&self, owner_id: &str) -> u64 {
        self.tab_owners.lock().await.generation(owner_id)
    }

    pub(in crate::workspace) async fn proxy_commit_target(
        &self,
        id: &str,
        owner: &str,
        generation: u64,
    ) -> bool {
        let mut owners = self.tab_owners.lock().await;
        if owners.generation(owner) == generation {
            return owners.register_if_unowned(id, owner, None);
        }
        if owners.owner_of(id).is_none() {
            owners.queue_close(id, owner);
            drop(owners);
            let _guard = self.browser.lock().await;
            self.retry_closing(Some(owner)).await;
        }
        false
    }

    pub async fn close_tabs_for_owner(&self, owner_id: &str) {
        {
            // 不先等浏览器锁：新建、恢复可能正持锁等待 Chrome 回执。
            let mut owners = self.tab_owners.lock().await;
            owners.take_owner_tabs(owner_id);
            let mut map = self.cdp_tabs.lock().await;
            self.pending
                .lock()
                .await
                .retain(|_, req| req.owner != owner_id);
            detach_matching(&mut map, |h| h.owner_id == owner_id);
            if owners.closing_ids(Some(owner_id)).is_empty() {
                return;
            }
        }
        let _browser = self.browser.lock().await;
        self.retry_closing(Some(owner_id)).await;
    }

    /// 调用方持有浏览器锁，清理过程不持有归属锁。每轮重新核实端点，避免端口复用误关新实例页面。
    pub(super) async fn retry_closing(&self, owner: Option<&str>) {
        for _ in 0..3 {
            let (expected, ids) = {
                let owners = self.tab_owners.lock().await;
                let Some(endpoint) = owners.browser_endpoint() else {
                    return;
                };
                (endpoint.to_owned(), owners.closing_ids(owner))
            };
            let Some(port) = browser_endpoint_port(&expected) else {
                return;
            };
            if ids.is_empty() {
                return;
            }
            let Some(actual) = probe_cdp_info(port)
                .await
                .and_then(|info| info.browser_ws_url)
                .and_then(|url| normalize_loopback_ws_url(&url).ok())
                .filter(|url| browser_endpoint_port(url) == Some(port))
            else {
                continue;
            };
            if actual != expected {
                self.tab_owners.lock().await.confirm_closed(&ids);
                return;
            }
            let mut closed = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                for id in &ids {
                    if cdp_close_tab(port, id).await.is_ok() {
                        closed.push(id.clone());
                    }
                }
            })
            .await;
            // 不以可附着页面列表判断消失：暂时缺少调试地址的页面仍可能存活。
            if closed.len() < ids.len()
                && let Ok((200, bytes)) =
                    cdp_http_request("GET", port, "/json/list", PROBE_TIMEOUT).await
                && let Ok(live) = serde_json::from_slice::<Vec<TargetId>>(&bytes)
            {
                closed.extend(
                    ids.into_iter()
                        .filter(|id| !live.iter().any(|t| t.id == *id)),
                );
            }
            if !closed.is_empty() {
                self.tab_owners.lock().await.confirm_closed(&closed);
            }
        }
    }
}
