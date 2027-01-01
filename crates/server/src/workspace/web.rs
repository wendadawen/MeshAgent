//! 桌面端内置浏览器注册与 AI CDP 隔离代理状态管理器。
//!
//! 零外部 Chrome 扫描、零截图推流：仅接受桌面端 Electron Chromium 经 `RegisterDesktopBrowser`
//! 注册的本机回环调试端口与可选 bearer 令牌，并维护跨会话标签页/上下文归属与配额账本。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use chrono::Utc;
use serde_json::Value;

use crate::util::lock_unpoisoned;
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_http::{
    CdpTargetInfo, cdp_browser_endpoint, cdp_close_target, cdp_list_targets, cdp_version_json,
    collect_blocked_ports,
};
use crate::workspace::web_quota::{ReservationGen, SessionTabQuota};

const DESKTOP_BROWSER_NOT_CONNECTED: &str =
    "桌面端内置浏览器未连接，请先打开 MeshAgent 桌面端后重试";

fn now_millis() -> u64 {
    Utc::now().timestamp_millis().max(0) as u64
}

const MAX_UPSTREAM_TOKEN_BYTES: usize = 4096;

fn validate_upstream_token(token: Option<String>) -> Result<Option<String>, WorkspaceError> {
    let Some(raw) = token else {
        return Ok(None);
    };
    if raw.len() > MAX_UPSTREAM_TOKEN_BYTES {
        return Err(WorkspaceError::InvalidPath(
            "桌面端浏览器令牌超出长度上限（4096 字节）".into(),
        ));
    }
    if raw.is_empty() || raw.trim().is_empty() || raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(WorkspaceError::InvalidPath(
            "桌面端浏览器令牌不能包含空白或控制字符".into(),
        ));
    }
    Ok(Some(raw))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RegisteredDesktopBrowser {
    conn_id: uuid::Uuid,
    port: u16,
    token: Option<String>,
}

/// 桌面端内置浏览器注册中心与跨会话标签/上下文归属账本。
#[derive(Clone)]
pub struct WebPreviewManager {
    data_dir: PathBuf,
    desktop_browser: Arc<StdMutex<Option<RegisteredDesktopBrowser>>>,
    browser_ws_path: Arc<StdMutex<Option<String>>>,
    proxy_port: Arc<AtomicU16>,
    extra_blocked_ports: Arc<StdMutex<Vec<u16>>>,
    quota: Arc<StdMutex<SessionTabQuota>>,
    evict_lock: Arc<tokio::sync::Mutex<()>>,
    session_workspaces: Arc<StdMutex<HashMap<String, PathBuf>>>,
    remote_snapshot_state: Arc<crate::workspace::web_remote::RemoteSnapshotState>,
}

impl WebPreviewManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            desktop_browser: Arc::new(StdMutex::new(None)),
            browser_ws_path: Arc::new(StdMutex::new(None)),
            proxy_port: Arc::new(AtomicU16::new(0)),
            extra_blocked_ports: Arc::new(StdMutex::new(Vec::new())),
            quota: Arc::default(),
            evict_lock: Arc::new(tokio::sync::Mutex::new(())),
            session_workspaces: Arc::default(),
            remote_snapshot_state: Arc::default(),
        }
    }

    /// 登记会话绑定的工作区根目录，供 AI `DOM.setFileInputFiles` 白名单校验复用。
    pub fn register_session_workspace(&self, owner_id: &str, workspace_dir: PathBuf) {
        if owner_id.trim().is_empty() || workspace_dir.as_os_str().is_empty() {
            return;
        }
        lock_unpoisoned(&self.session_workspaces).insert(owner_id.to_owned(), workspace_dir);
    }

    pub(super) fn session_workspace_dir(&self, owner_id: &str) -> Option<PathBuf> {
        lock_unpoisoned(&self.session_workspaces)
            .get(owner_id)
            .cloned()
    }

    pub(super) fn remote_snapshot_state(
        &self,
    ) -> &crate::workspace::web_remote::RemoteSnapshotState {
        &self.remote_snapshot_state
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(super) fn set_proxy_port(&self, port: u16) {
        self.proxy_port.store(port, Ordering::Relaxed);
    }

    /// 注册动态绑定的内部回环监听端口（网关、Team MCP、`bg_mcp`），纳入 SSRF 禁访表。
    pub fn add_blocked_loopback_port(&self, port: u16) {
        let mut guard = lock_unpoisoned(&self.extra_blocked_ports);
        if port > 0 && !guard.contains(&port) {
            guard.push(port);
        }
    }

    /// 汇总全部需对 AI 浏览器导航/请求改写禁访的本机回环端口（代理、网关/MCP、桌面端调试端口）。
    pub fn blocked_loopback_ports(&self) -> Vec<u16> {
        let desktop_port = lock_unpoisoned(&self.desktop_browser)
            .as_ref()
            .map_or(0, |b| b.port);
        collect_blocked_ports(
            desktop_port,
            self.proxy_port.load(Ordering::Relaxed),
            &self.extra_blocked_ports,
        )
    }

    /// 注册或注销桌面端内置 Chromium 的回环 CDP 端口与可选 bearer 令牌。
    ///
    /// - `port == 0`：仅当已注册记录归属该 `conn_id`（或测试传入 `Uuid::nil()`）时清除；
    /// - `port > 0`：拒绝注册到 `proxy_port` 或 `extra_blocked_ports`（防回环自循环/SSRF），
    ///   并校验 `token` 非空且不含空白/控制字符。
    pub fn register_desktop_browser(
        &self,
        conn_id: uuid::Uuid,
        port: u16,
        token: Option<String>,
    ) -> Result<(), WorkspaceError> {
        if port == 0 {
            let mut reg = lock_unpoisoned(&self.desktop_browser);
            if reg
                .as_ref()
                .is_some_and(|cur| conn_id.is_nil() || cur.conn_id == conn_id)
            {
                *reg = None;
                *lock_unpoisoned(&self.browser_ws_path) = None;
                lock_unpoisoned(&self.quota).clear();
            }
            return Ok(());
        }
        let proxy_port = self.proxy_port.load(Ordering::Relaxed);
        if port == proxy_port || lock_unpoisoned(&self.extra_blocked_ports).contains(&port) {
            return Err(WorkspaceError::InvalidPath(
                "安全限制：桌面端浏览器端口不得与 Hub 内部监听端口冲突".into(),
            ));
        }
        let validated_token = validate_upstream_token(token)?;
        let mut reg = lock_unpoisoned(&self.desktop_browser);
        let upstream_changed = reg
            .as_ref()
            .is_some_and(|cur| cur.port != port || cur.token != validated_token);
        *reg = Some(RegisteredDesktopBrowser {
            conn_id,
            port,
            token: validated_token,
        });
        if upstream_changed {
            *lock_unpoisoned(&self.browser_ws_path) = None;
            lock_unpoisoned(&self.quota).clear();
        }
        Ok(())
    }

    /// 连接断开时清理仍归属该连接的桌面端浏览器注册。
    pub fn unregister_desktop_browser_for_conn(&self, conn_id: uuid::Uuid) {
        let mut reg = lock_unpoisoned(&self.desktop_browser);
        if reg.as_ref().is_some_and(|cur| cur.conn_id == conn_id) {
            *reg = None;
            *lock_unpoisoned(&self.browser_ws_path) = None;
            lock_unpoisoned(&self.quota).clear();
        }
    }

    /// 获取已注册的桌面端内置浏览器回环上游 `(port, token)`；未注册时直接报错，零外部 Chrome 扫描。
    pub fn desktop_browser_upstream(&self) -> Result<(u16, Option<String>), WorkspaceError> {
        lock_unpoisoned(&self.desktop_browser)
            .as_ref()
            .map(|reg| (reg.port, reg.token.clone()))
            .ok_or_else(|| WorkspaceError::BrowserConnection(DESKTOP_BROWSER_NOT_CONNECTED.into()))
    }

    pub(super) fn current_browser_ws_path(&self) -> Option<String> {
        lock_unpoisoned(&self.browser_ws_path).clone()
    }

    pub(super) fn set_browser_ws_path(&self, path: Option<String>) {
        *lock_unpoisoned(&self.browser_ws_path) = path;
    }

    /// 查询桌面端内置浏览器的 `/json/version` 元数据并刷新当前浏览器调试路径。
    pub(super) async fn fetch_cdp_version(&self) -> Result<(u16, Value), WorkspaceError> {
        let (port, token) = self.desktop_browser_upstream()?;
        let version = cdp_version_json(port, token.as_deref()).await?;
        if let Some(path) = version
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .and_then(|raw| raw.find("/devtools/").map(|idx| &raw[idx..]))
        {
            self.set_browser_ws_path(Some(path.trim_start_matches('/').to_owned()));
        }
        Ok((port, version))
    }

    /// 校验并返回上游当前浏览器级调试 WebSocket 相对路径（如 `devtools/browser/<id>`）。
    pub(super) async fn resolve_browser_ws_path(&self) -> Result<String, WorkspaceError> {
        if let Some(cached) = self.current_browser_ws_path() {
            return Ok(cached);
        }
        let (port, token) = self.desktop_browser_upstream()?;
        let endpoint = cdp_browser_endpoint(port, token.as_deref()).await?;
        let path = endpoint
            .find("/devtools/")
            .map(|idx| endpoint[idx..].trim_start_matches('/').to_owned())
            .ok_or_else(|| WorkspaceError::BrowserConnection("浏览器调试实例地址无效".into()))?;
        self.set_browser_ws_path(Some(path.clone()));
        Ok(path)
    }

    /// 查询桌面端内置浏览器当前全部页面目标清单。
    pub(super) async fn fetch_cdp_targets(
        &self,
    ) -> Result<(u16, Vec<CdpTargetInfo>), WorkspaceError> {
        let (port, token) = self.desktop_browser_upstream()?;
        let targets = cdp_list_targets(port, token.as_deref()).await?;
        let reg = lock_unpoisoned(&self.desktop_browser);
        if !reg
            .as_ref()
            .is_some_and(|r| r.port == port && r.token == token)
        {
            return Err(WorkspaceError::BrowserConnection("浏览器已切换".into()));
        }
        let mut quota = lock_unpoisoned(&self.quota);
        for tab in &targets {
            if let Some(owner) = &tab.owner {
                quota.record_tab_if_unowned(&tab.id, owner, tab.last_used);
            }
        }
        Ok((port, targets))
    }

    /// 优雅清空桌面端浏览器注册、会话工作区映射与会话归属账本。
    pub async fn shutdown(&self) {
        *lock_unpoisoned(&self.desktop_browser) = None;
        *lock_unpoisoned(&self.browser_ws_path) = None;
        lock_unpoisoned(&self.session_workspaces).clear();
        lock_unpoisoned(&self.quota).clear();
    }

    /// 登记页面目标归属（仅在未归属或已归属同一会话时写入，严禁静默夺取他会话标签）。
    pub(super) fn register_session_target(&self, target_id: &str, owner_id: &str) -> bool {
        if target_id.is_empty() || owner_id.is_empty() {
            return false;
        }
        lock_unpoisoned(&self.quota).record_tab_if_unowned(target_id, owner_id, now_millis())
    }

    /// 校验目标标签是否明确归属于指定会话。
    pub(super) fn is_target_owned(&self, target_id: &str, owner_id: &str) -> bool {
        !owner_id.is_empty() && lock_unpoisoned(&self.quota).owner_of(target_id) == Some(owner_id)
    }

    /// 返回指定会话当前登记的全部页面目标 ID。
    pub(super) fn owned_target_ids(&self, owner_id: &str) -> Vec<String> {
        lock_unpoisoned(&self.quota).session_tab_ids(owner_id)
    }

    /// 若 `opener_id` 已归属当前会话且 `target_id` 无其他会话归属，则继承归属。
    pub(super) fn try_inherit_tab_owner(
        &self,
        target_id: &str,
        opener_id: &str,
        owner_id: &str,
    ) -> bool {
        if owner_id.is_empty() || !self.is_target_owned(opener_id, owner_id) {
            return false;
        }
        lock_unpoisoned(&self.quota)
            .try_inherit_owner(target_id, opener_id, now_millis())
            .as_deref()
            == Some(owner_id)
    }

    /// 若 `context_id` 已归属当前会话且 `target_id` 无其他会话归属，则按隔离上下文继承归属。
    pub(super) fn try_inherit_tab_owner_by_context(
        &self,
        target_id: &str,
        context_id: &str,
        owner_id: &str,
    ) -> bool {
        if owner_id.is_empty() || !self.is_browser_context_owned_by(context_id, owner_id) {
            return false;
        }
        lock_unpoisoned(&self.quota)
            .try_inherit_owner_by_context(target_id, context_id, now_millis())
            .as_deref()
            == Some(owner_id)
    }

    #[cfg(test)]
    pub(super) fn record_browser_context_owner(&self, context_id: &str, owner_id: &str) {
        lock_unpoisoned(&self.quota).record_browser_context(context_id, owner_id);
    }

    pub(super) fn is_browser_context_owned_by(&self, context_id: &str, owner_id: &str) -> bool {
        lock_unpoisoned(&self.quota).is_browser_context_owned_by(context_id, owner_id)
    }

    pub(super) fn remove_browser_context(&self, context_id: &str) {
        lock_unpoisoned(&self.quota).remove_browser_context(context_id);
    }

    pub(super) fn try_reserve_browser_context(&self, owner_id: &str) -> Option<ReservationGen> {
        lock_unpoisoned(&self.quota).try_reserve_browser_context(owner_id)
    }

    pub(super) fn release_pending_browser_context(&self, reservation: ReservationGen) {
        lock_unpoisoned(&self.quota).release_pending_browser_context(reservation);
    }

    pub(super) fn finish_browser_context_reservation(
        &self,
        reservation: ReservationGen,
        context_id: Option<&str>,
        owner_id: &str,
    ) {
        lock_unpoisoned(&self.quota).finish_browser_context_reservation(
            reservation,
            context_id,
            owner_id,
        );
    }

    /// 为 AI 即将创建的标签页预占配额（串行化驱逐 + `snapshot_seq` 防误清 + 关闭失败回滚预占）。
    pub(super) async fn reserve_ai_tab_quota(
        &self,
        owner_id: &str,
    ) -> Result<ReservationGen, &'static str> {
        struct PendingGuard<'a> {
            quota: &'a StdMutex<SessionTabQuota>,
            owner: &'a str,
            reservation: ReservationGen,
            armed: bool,
        }
        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    lock_unpoisoned(self.quota)
                        .release_pending_ai_create(self.owner, self.reservation);
                }
            }
        }

        let _evict_guard = self.evict_lock.lock().await;
        let snapshot_seq = lock_unpoisoned(&self.quota).current_reg_seq();
        let (reservation, evict_ids) = match self.fetch_cdp_targets().await {
            Ok((_, live)) => {
                let mut quota = lock_unpoisoned(&self.quota);
                quota.prune_missing_before(&live, snapshot_seq);
                let protected: HashSet<_> = live
                    .iter()
                    .filter(|t| !t.reclaimable)
                    .map(|t| t.id.clone())
                    .collect();
                let evict = quota.eviction_candidates_for_add(owner_id, &live, &protected, 1);
                let reservation =
                    quota.try_reserve_pending_ai_create(owner_id, &live, &evict, 1)?;
                (reservation, evict)
            }
            Err(_) => {
                let reservation = lock_unpoisoned(&self.quota)
                    .try_reserve_pending_ai_create_offline(owner_id, 1)?;
                (reservation, Vec::new())
            }
        };
        let mut guard = PendingGuard {
            quota: &self.quota,
            owner: owner_id,
            reservation,
            armed: true,
        };
        if !evict_ids.is_empty() {
            let Ok((port, token)) = self.desktop_browser_upstream() else {
                return Err("桌面端内置浏览器已断开，无法驱逐旧标签页释放配额");
            };
            for tid in evict_ids {
                if cdp_close_target(port, token.as_deref(), &tid, true)
                    .await
                    .is_err()
                {
                    return Err("关闭待驱逐旧标签页失败，无法满足标签页配额上限");
                }
                lock_unpoisoned(&self.quota).remove_tab(&tid);
            }
        }
        guard.armed = false;
        Ok(reservation)
    }

    /// 释放一个指定双维度代际的在途 AI 建标签预占计数。
    pub(super) fn release_owner_quota(&self, owner_id: &str, reservation: ReservationGen) {
        lock_unpoisoned(&self.quota).release_pending_ai_create(owner_id, reservation);
    }

    /// 关闭指定会话名下的全部受管标签页（携带可选 bearer 令牌调用回环 `GET /json/close/{id}`）。
    pub(super) async fn close_session_targets(&self, owner_id: &str) {
        let target_ids = self.owned_target_ids(owner_id);
        if target_ids.is_empty() {
            return;
        }
        let Ok((port, token)) = self.desktop_browser_upstream() else {
            let mut quota = lock_unpoisoned(&self.quota);
            for tid in target_ids {
                quota.remove_tab(&tid);
            }
            return;
        };
        for tid in target_ids {
            match cdp_close_target(port, token.as_deref(), &tid, false).await {
                Ok(()) => lock_unpoisoned(&self.quota).remove_tab(&tid),
                Err(err) => {
                    tracing::debug!(owner_id, target_id = %tid, "关闭会话标签页失败: {err}");
                }
            }
        }
    }

    /// 归档或清理会话时关闭其全部标签页并释放上下文、工作区映射、上传快照与预占配额记录。
    pub async fn cleanup_session_owner(&self, owner_id: &str) {
        self.close_session_targets(owner_id).await;
        {
            let mut quota = lock_unpoisoned(&self.quota);
            let _ = quota.take_session_tabs(owner_id);
            quota.clear_pending_ai_create(owner_id);
        }
        lock_unpoisoned(&self.session_workspaces).remove(owner_id);
        let data_dir = self.data_dir.clone();
        let owner = owner_id.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            crate::workspace::web_upload::cleanup_owner_upload_snapshots(&data_dir, &owner);
        })
        .await;
    }

    /// 供移动端/远端只读拉取指定会话归属的桌面端浏览器实时快照。
    pub async fn fetch_remote_snapshot(
        &self,
        owner_id: &str,
        tab_id: Option<&str>,
        max_width: Option<u32>,
        quality: Option<u8>,
    ) -> Result<mesh_protocol::RemoteBrowserSnapshot, WorkspaceError> {
        crate::workspace::web_remote::fetch_remote_snapshot(
            self, owner_id, tab_id, max_width, quality,
        )
        .await
    }
}

#[cfg(test)]
#[path = "web_resilience_tests.rs"]
pub(in crate::workspace) mod resilience_tests;
