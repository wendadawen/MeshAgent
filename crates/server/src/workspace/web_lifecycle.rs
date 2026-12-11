//! 共享浏览器的实例识别、标签清单与恢复。

use std::sync::atomic::Ordering;

use mesh_protocol::{CdpTargetInfo, WebBrowserInfo};
use serde_json::Value;
use tokio_tungstenite::tungstenite::http::Uri;

use super::{WebPreviewManager, recovery};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_browser::{
    cdp_close_tab, cdp_create_tab, discover_existing_cdp, launch_managed_browser, probe_cdp_port,
};
use crate::workspace::web_cdp::parse_cdp_target;
use crate::workspace::web_http::{loopback_http_get, normalize_loopback_ws_url};

impl WebPreviewManager {
    /// 复用浏览器与登录态；仅在浏览器实例实际更换时恢复托管标签。
    pub async fn ensure_browser(
        &self,
        owner_id: Option<&str>,
    ) -> Result<WebBrowserInfo, WorkspaceError> {
        let mut guard = self.browser.lock().await;
        let (port, browser_name, managed) = if let Some(browser) = guard.as_mut()
            && browser.is_running()
        {
            let port = browser.port;
            let Some(name) = probe_cdp_port(port).await else {
                drop(guard);
                self.recover_unhealthy_headless_browser(owner_id.unwrap_or(""), port, "")
                    .await;
                return Err(WorkspaceError::BrowserConnection(
                    "浏览器正在恢复，请重试连接".into(),
                ));
            };
            (port, name, true)
        } else {
            guard.take();
            if let Some(info) = self.discover_preview_browser().await {
                info
            } else {
                match launch_managed_browser(&self.data_dir).await {
                    Ok(launched) => {
                        let info = (launched.port, launched.name.clone(), true);
                        *guard = Some(launched);
                        info
                    }
                    Err(err) => match recovery::discover_after_launch_race().await {
                        Some((port, name)) => {
                            let owned =
                                recovery::is_owned_detached_browser(port, &self.data_dir).await;
                            (port, name, owned)
                        }
                        None => return Err(err),
                    },
                }
            }
        };
        let targets = self.activate_browser(port, managed, owner_id).await?;
        Ok(WebBrowserInfo {
            port,
            cdp_url: format!("http://127.0.0.1:{port}"),
            browser_name,
            managed,
            targets,
        })
    }

    /// 由持有浏览器锁的调用方执行，保证并发连接与自动恢复只创建一次旧标签。
    pub(super) async fn activate_browser(
        &self,
        port: u16,
        managed: bool,
        owner_id: Option<&str>,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let endpoint = self.browser_endpoint(port).await?;
        let live = self.raw_cdp_targets(port).await?;
        let pending = {
            let mut owners = self.tab_owners.lock().await;
            owners.select_browser(&endpoint, managed, &live);
            if managed {
                owners.pending_restore()
            } else {
                Vec::new()
            }
        };
        self.last_port.store(port, Ordering::Relaxed);
        if let Err(err) = self.ensure_monitor(&endpoint, managed).await {
            tracing::warn!(port, "监听 Chrome 标签与下载事件失败: {err}");
        }

        let mut restored_owners = std::collections::HashMap::new();
        for (old_id, tab) in pending {
            match open_target(port, tab.url.as_deref()).await {
                Ok(target) => {
                    let owner = self.tab_owners.lock().await.restore_tab(&old_id, &target);
                    if let Some(owner) = owner {
                        restored_owners
                            .entry(owner)
                            .or_insert_with(|| target.id.clone());
                    } else {
                        let _ = cdp_close_tab(port, &target.id).await;
                    }
                }
                Err(err) => tracing::warn!(owner_id = %tab.owner_id, "恢复网页标签失败: {err}"),
            }
        }
        for (owner, active) in restored_owners {
            self.notify_targets_changed(&owner, Some(active));
        }

        let mut owners = self.tab_owners.lock().await;
        let live = self.raw_cdp_targets(port).await?;
        let targets = owners.sync_and_filter(&live, owner_id);
        if !targets.is_empty() {
            return Ok(targets);
        }
        if let Some(owner) = owner_id
            && let Some(claimed) = owners.claim_unowned_blank(&live, owner)
        {
            return Ok(vec![claimed]);
        }
        drop(owners);
        Ok(vec![self.open_owned_tab(port, None, owner_id).await?])
    }

    async fn discover_preview_browser(&self) -> Option<(u16, String, bool)> {
        let previous = self
            .tab_owners
            .lock()
            .await
            .managed_endpoint()
            .map(str::to_owned);
        if let Some(port) = previous
            .as_deref()
            .and_then(|endpoint| endpoint.parse::<Uri>().ok())
            .and_then(|endpoint| endpoint.port_u16())
            && let Some(name) = probe_cdp_port(port).await
            && recovery::is_owned_detached_browser(port, &self.data_dir).await
        {
            return Some((port, name, true));
        }
        let (port, name) = discover_existing_cdp().await?;
        let owned = recovery::is_owned_detached_browser(port, &self.data_dir).await;
        (owned || previous.is_none()).then_some((port, name, owned))
    }

    async fn open_owned_tab(
        &self,
        port: u16,
        url: Option<&str>,
        owner_id: Option<&str>,
    ) -> Result<CdpTargetInfo, WorkspaceError> {
        let target = open_target(port, url).await?;
        if let Some(owner) = owner_id {
            self.tab_owners
                .lock()
                .await
                .register(&target.id, owner, Some(&target.url));
            self.notify_targets_changed(owner, Some(target.id.clone()));
        }
        Ok(target)
    }

    pub async fn cdp_new_tab(
        &self,
        port: u16,
        url: Option<&str>,
        owner_id: Option<&str>,
    ) -> Result<CdpTargetInfo, WorkspaceError> {
        let _guard = self.browser.lock().await;
        self.check_instance(port).await?;
        self.open_owned_tab(port, url, owner_id).await
    }

    pub async fn cdp_close_tab(&self, port: u16, target_id: &str) -> Result<(), WorkspaceError> {
        let _guard = self.browser.lock().await;
        self.check_instance(port).await?;
        cdp_close_tab(port, target_id).await?;
        if let Some(owner) = self.tab_owners.lock().await.remove(target_id) {
            self.notify_targets_changed(&owner, None);
        }
        Ok(())
    }

    pub async fn cdp_targets(
        &self,
        port: u16,
        owner_id: Option<&str>,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        let _guard = self.browser.lock().await;
        let mut owners = self.tab_owners.lock().await;
        let live = self.raw_cdp_targets(port).await?;
        // 清单读取后验证实例，避免用恰好重启的 Chrome 清单删除待恢复标签。
        if self.last_port.load(Ordering::Relaxed) != port
            || !owners.is_browser(&self.browser_endpoint(port).await?)
        {
            return Err(WorkspaceError::BrowserConnection(
                "浏览器实例已变更，请重新连接".into(),
            ));
        }
        Ok(owners.sync_and_filter(&live, owner_id))
    }

    async fn check_instance(&self, port: u16) -> Result<(), WorkspaceError> {
        if self.last_port.load(Ordering::Relaxed) == port {
            let endpoint = self.browser_endpoint(port).await?;
            if self.tab_owners.lock().await.is_browser(&endpoint) {
                return Ok(());
            }
        }
        Err(WorkspaceError::BrowserConnection(
            "浏览器实例已变更，请重新连接".into(),
        ))
    }

    async fn browser_endpoint(&self, port: u16) -> Result<String, WorkspaceError> {
        let version = self.browser_version_json(port).await?;
        let raw = version
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| WorkspaceError::BrowserConnection("浏览器未返回调试实例地址".into()))?;
        let endpoint = normalize_loopback_ws_url(raw)?;
        if endpoint.parse::<Uri>().is_ok_and(|uri| {
            uri.port_u16() == Some(port) && uri.path().starts_with("/devtools/browser/")
        }) {
            return Ok(endpoint);
        }
        Err(WorkspaceError::BrowserConnection(
            "浏览器调试实例地址无效".into(),
        ))
    }

    pub(in crate::workspace) async fn browser_version_json(
        &self,
        port: u16,
    ) -> Result<Value, WorkspaceError> {
        let (status, _, bytes) =
            loopback_http_get("127.0.0.1", "127.0.0.1", port, "/json/version").await?;
        if status >= 400 {
            return Err(WorkspaceError::Io(format!(
                "CDP /json/version 返回状态码 {status}"
            )));
        }
        serde_json::from_slice(&bytes)
            .map_err(|err| WorkspaceError::Io(format!("解析 CDP 版本信息失败: {err}")))
    }

    pub(super) async fn raw_cdp_targets(
        &self,
        port: u16,
    ) -> Result<Vec<CdpTargetInfo>, WorkspaceError> {
        if port == 0 {
            return Err(WorkspaceError::InvalidPath("CDP 端口必须大于 0".into()));
        }
        let (status, _, bytes) =
            loopback_http_get("127.0.0.1", "127.0.0.1", port, "/json/list").await?;
        if status >= 400 {
            return Err(WorkspaceError::Io(format!(
                "CDP 端口 {port} 返回状态码 {status}"
            )));
        }
        let list: Vec<Value> = serde_json::from_slice(&bytes)
            .map_err(|err| WorkspaceError::Io(format!("解析 CDP 页面列表失败: {err}")))?;
        Ok(list.iter().filter_map(parse_cdp_target).collect())
    }
}

async fn open_target(port: u16, url: Option<&str>) -> Result<CdpTargetInfo, WorkspaceError> {
    let item = cdp_create_tab(port, url).await?;
    parse_cdp_target(&item)
        .ok_or_else(|| WorkspaceError::Io("新建标签页未返回有效的 CDP 调试地址".into()))
}
