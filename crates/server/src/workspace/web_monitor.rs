//! 监听 Chrome 的真实标签及下载事件。只有托管实例写入 Hub 的私有下载暂存目录。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mesh_protocol::{Event, EventEnvelope, FileChunk, WebDownloadInfo, WebDownloadStatus};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use super::{CdpSocket, WebPreviewManager, connect_cdp_socket};
use crate::workspace::file_content::read_file_chunk;
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_http::{HTTP_TIMEOUT, validate_target_id};
use crate::workspace::web_tabs::TabOwnership;

const MAX_DOWNLOADS: usize = 64;
const UNOWNED_TTL: Duration = Duration::from_secs(300);
const FINISHED_TTL: Duration = Duration::from_secs(86_400);

pub(super) struct BrowserMonitor {
    pub(super) endpoint: String,
    task: JoinHandle<()>,
    download_dir: Option<PathBuf>,
}

impl Drop for BrowserMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Download {
    endpoint: String,
    owner_id: Option<String>,
    path: PathBuf,
    info: WebDownloadInfo,
    changed_at: Instant,
}

#[derive(Default)]
pub(super) struct WebDownloads {
    entries: Mutex<HashMap<String, Download>>,
}

#[derive(Clone)]
pub(in crate::workspace) struct PageDownloads {
    downloads: Arc<WebDownloads>,
    endpoint: String,
    dir: PathBuf,
    owner_id: String,
}

impl PageDownloads {
    pub(in crate::workspace) async fn begin(&self, event: &Value) -> Option<String> {
        let params = event.get("params")?;
        let id = valid_guid(params)?;
        let name = suggested_name(params);
        self.downloads
            .begin(id, &self.endpoint, &self.dir, Some(&self.owner_id), name)
            .await
            .map(|_| id.to_owned())
    }
}

fn valid_guid(params: &Value) -> Option<&str> {
    let raw = params.get("guid")?.as_str()?;
    validate_target_id(raw).ok().filter(|id| *id == raw)
}

fn suggested_name(params: &Value) -> &str {
    params
        .get("suggestedFilename")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("download")
}

impl WebDownloads {
    /// 合并浏览器级与页面级事件。子框架发起下载时由页面连接补充根会话归属。
    async fn begin(
        &self,
        id: &str,
        endpoint: &str,
        dir: &Path,
        owner_id: Option<&str>,
        file_name: &str,
    ) -> Option<bool> {
        let mut entries = self.entries.lock().await;
        if let Some(entry) = entries.get_mut(id) {
            if entry.endpoint != endpoint {
                return None;
            }
            if entry.owner_id.is_none() && owner_id.is_some() {
                entry.owner_id = owner_id.map(str::to_owned);
                return Some(true);
            }
            return (entry.owner_id.as_deref() == owner_id || owner_id.is_none()).then_some(false);
        }
        if entries.len() >= MAX_DOWNLOADS {
            return None;
        }
        entries.insert(
            id.to_owned(),
            Download {
                endpoint: endpoint.to_owned(),
                owner_id: owner_id.map(str::to_owned),
                path: dir.join(id),
                info: WebDownloadInfo {
                    id: id.to_owned(),
                    file_name: file_name.chars().take(255).collect(),
                    received_bytes: 0,
                    total_bytes: 0,
                    status: WebDownloadStatus::Downloading,
                },
                changed_at: Instant::now(),
            },
        );
        Some(owner_id.is_some())
    }

    async fn progress(&self, endpoint: &str, params: &Value) {
        let Some(id) = valid_guid(params) else { return };
        let mut entries = self.entries.lock().await;
        let Some(entry) = entries
            .get_mut(id)
            .filter(|entry| entry.endpoint == endpoint)
        else {
            return;
        };
        let bytes = |key| {
            params
                .get(key)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map_or(0, |n| n as u64)
        };
        entry.info.received_bytes = bytes("receivedBytes");
        entry.info.total_bytes = bytes("totalBytes");
        entry.info.status = match params.get("state").and_then(Value::as_str) {
            Some("completed") => WebDownloadStatus::Completed,
            Some("canceled") => WebDownloadStatus::Canceled,
            _ => WebDownloadStatus::Downloading,
        };
        entry.changed_at = Instant::now();
        if entry.info.status == WebDownloadStatus::Canceled {
            let path = entry.path.clone();
            drop(entries);
            remove_download_files(&path).await;
        }
    }

    async fn mark_interrupted(&self, endpoint: &str) {
        let mut entries = self.entries.lock().await;
        for entry in entries.values_mut() {
            if entry.endpoint == endpoint && entry.info.status == WebDownloadStatus::Downloading {
                entry.info.status = WebDownloadStatus::Canceled;
                entry.changed_at = Instant::now();
            }
        }
    }

    async fn expired(&self) -> Vec<(String, Download)> {
        let mut entries = self.entries.lock().await;
        let stale: Vec<String> = entries
            .iter()
            .filter_map(|(id, entry)| {
                let elapsed = entry.changed_at.elapsed();
                ((entry.owner_id.is_none() && elapsed >= UNOWNED_TTL)
                    || (entry.info.status != WebDownloadStatus::Downloading
                        && elapsed >= FINISHED_TTL))
                    .then(|| id.clone())
            })
            .collect();
        stale
            .into_iter()
            .filter_map(|id| entries.remove(&id).map(|entry| (id, entry)))
            .collect()
    }
}

async fn remove_download_files(path: &Path) {
    for target in [path.to_path_buf(), path.with_extension("crdownload")] {
        if let Err(err) = tokio::fs::remove_file(&target).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("清理浏览器暂存附件失败: {err}");
        }
    }
}

fn download_missing() -> WorkspaceError {
    WorkspaceError::NotFound("浏览器下载不存在或已被清理".into())
}

fn cdp_request(id: u64, method: &str, params: Value) -> Message {
    Message::Text(
        json!({ "id": id, "method": method, "params": params })
            .to_string()
            .into(),
    )
}

async fn cdp_command(
    ws: &mut CdpSocket,
    id: u64,
    method: &str,
    params: Value,
    mut buffered: Option<&mut Vec<Value>>,
) -> Result<(), WorkspaceError> {
    tokio::time::timeout(HTTP_TIMEOUT, async {
        ws.send(cdp_request(id, method, params))
            .await
            .map_err(|err| WorkspaceError::BrowserConnection(err.to_string()))?;
        while let Some(Ok(message)) = ws.next().await {
            if let Message::Text(text) = message
                && let Ok(payload) = serde_json::from_str::<Value>(&text)
            {
                if payload.get("id").and_then(Value::as_u64) == Some(id) {
                    return if let Some(err) = payload.get("error") {
                        Err(WorkspaceError::BrowserConnection(err.to_string()))
                    } else {
                        Ok(())
                    };
                }
                if let Some(events) = buffered.as_deref_mut()
                    && payload.get("method").is_some()
                {
                    events.push(payload);
                }
            }
        }
        Err(WorkspaceError::BrowserConnection("浏览器连接已关闭".into()))
    })
    .await
    .map_err(|_| WorkspaceError::BrowserConnection("浏览器指令超时".into()))?
}

struct MonitorEvents {
    endpoint: String,
    dir: Option<PathBuf>,
    owners: Arc<Mutex<TabOwnership>>,
    downloads: Arc<WebDownloads>,
    events: broadcast::Sender<EventEnvelope>,
}

impl MonitorEvents {
    async fn run(self, mut ws: CdpSocket) {
        let mut next_id = 3;
        let mut cleanup = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = cleanup.tick() => {
                    for (id, entry) in self.downloads.expired().await {
                        if entry.endpoint == self.endpoint && entry.info.status == WebDownloadStatus::Downloading {
                            let _ = tokio::time::timeout(HTTP_TIMEOUT, ws.send(
                                cdp_request(next_id, "Browser.cancelDownload", json!({ "guid": id }))
                            )).await;
                            next_id += 1;
                        }
                        remove_download_files(&entry.path).await;
                    }
                }
                message = ws.next() => {
                    let Some(Ok(message)) = message else { break };
                    let Message::Text(text) = message else {
                        if matches!(message, Message::Close(_)) { break }
                        continue;
                    };
                    let Ok(event) = serde_json::from_str::<Value>(&text) else { continue };
                    if let Some(cancel_guid) = self.handle_event(&event).await {
                        let _ = tokio::time::timeout(HTTP_TIMEOUT, ws.send(
                            cdp_request(next_id, "Browser.cancelDownload", json!({ "guid": cancel_guid }))
                        )).await;
                        next_id += 1;
                    }
                }
            }
        }
        self.downloads.mark_interrupted(&self.endpoint).await;
    }

    async fn handle_event(&self, event: &Value) -> Option<String> {
        let params = event.get("params")?;
        match event.get("method").and_then(Value::as_str) {
            Some("Target.targetCreated" | "Target.targetInfoChanged") => {
                self.target_info(params).await;
            }
            Some("Browser.downloadWillBegin") if self.dir.is_some() => {
                if let (Some(dir), Some(id)) = (&self.dir, valid_guid(params))
                    && !self.download_begin(dir, id, params).await
                {
                    return Some(id.to_owned());
                }
            }
            Some("Browser.downloadProgress") if self.dir.is_some() => {
                self.downloads.progress(&self.endpoint, params).await;
            }
            _ => {}
        }
        None
    }

    async fn target_info(&self, params: &Value) {
        let Some(target) = params
            .get("targetInfo")
            .filter(|target| target.get("type").and_then(Value::as_str) == Some("page"))
        else {
            return;
        };
        let Some(id) = target.get("targetId").and_then(Value::as_str) else {
            return;
        };
        let url = target.get("url").and_then(Value::as_str);
        let opener_id = target.get("openerId").and_then(Value::as_str);
        let opener_frame_id = target.get("openerFrameId").and_then(Value::as_str);
        let mut owners = self.owners.lock().await;
        if !owners.is_browser(&self.endpoint) {
            return;
        }
        if owners.owner_of(id).is_some() {
            if let Some(url) = url {
                owners.update_url(id, url);
            }
        } else if let Some(owner) = owners.claim_from_opener(id, opener_id, opener_frame_id, url) {
            let _ = self.events.send(EventEnvelope {
                seq: 0,
                ts: Utc::now().timestamp_millis(),
                session_id: Some(owner.clone()),
                event: Event::WebTargetsChanged {
                    owner_id: owner,
                    active_target_id: Some(id.to_owned()),
                },
            });
        }
    }

    async fn download_begin(&self, dir: &Path, id: &str, params: &Value) -> bool {
        let owner = {
            let owners = self.owners.lock().await;
            if !owners.is_browser(&self.endpoint) {
                None
            } else {
                params
                    .get("frameId")
                    .and_then(Value::as_str)
                    .and_then(|id| owners.owner_of(id))
                    .map(str::to_owned)
            }
        };
        let name = suggested_name(params);
        let Some(new_owner) = self
            .downloads
            .begin(id, &self.endpoint, dir, owner.as_deref(), name)
            .await
        else {
            return false;
        };
        if let Some(owner) = owner.filter(|_| new_owner) {
            let _ = self.events.send(EventEnvelope {
                seq: 0,
                ts: Utc::now().timestamp_millis(),
                session_id: Some(owner),
                event: Event::WebDownloadRequested {
                    tab_id: String::new(),
                    url: String::new(),
                    file_name: name.to_owned(),
                    download_id: Some(id.to_owned()),
                },
            });
        }
        true
    }
}

impl WebPreviewManager {
    pub(super) async fn ensure_monitor(
        &self,
        endpoint: &str,
        managed: bool,
    ) -> Result<(), WorkspaceError> {
        let mut monitor = self.monitor.lock().await;
        if monitor
            .as_ref()
            .is_some_and(|monitor| monitor.endpoint == endpoint && !monitor.task.is_finished())
        {
            return Ok(());
        }
        let mut ws = connect_cdp_socket(endpoint).await?;
        let mut initial_events = Vec::new();
        cdp_command(
            &mut ws,
            1,
            "Target.setDiscoverTargets",
            json!({ "discover": true }),
            Some(&mut initial_events),
        )
        .await?;
        let download_dir = if managed {
            match self.configure_downloads(&mut ws, &mut initial_events).await {
                Ok(dir) => Some(dir),
                Err(err) => {
                    tracing::warn!("Chrome 下载暂存不可用: {err}");
                    None
                }
            }
        } else {
            None
        };
        let events = MonitorEvents {
            endpoint: endpoint.to_owned(),
            dir: download_dir.clone(),
            owners: Arc::clone(&self.tab_owners),
            downloads: Arc::clone(&self.downloads),
            events: self.ephemeral_tx.clone(),
        };
        for event in initial_events {
            if let Some(cancel_guid) = events.handle_event(&event).await {
                let _ = tokio::time::timeout(
                    HTTP_TIMEOUT,
                    ws.send(cdp_request(
                        0,
                        "Browser.cancelDownload",
                        json!({ "guid": cancel_guid }),
                    )),
                )
                .await;
            }
        }
        let task = tokio::spawn(events.run(ws));
        *monitor = Some(BrowserMonitor {
            endpoint: endpoint.to_owned(),
            task,
            download_dir,
        });
        Ok(())
    }

    async fn configure_downloads(
        &self,
        ws: &mut CdpSocket,
        buffered: &mut Vec<Value>,
    ) -> Result<PathBuf, WorkspaceError> {
        tokio::fs::create_dir_all(&self.download_dir)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        let dir = tokio::fs::canonicalize(&self.download_dir)
            .await
            .map_err(|err| WorkspaceError::Io(err.to_string()))?;
        cdp_command(
            ws,
            2,
            "Browser.setDownloadBehavior",
            json!({
                "behavior": "allowAndName",
                "downloadPath": dir,
                "eventsEnabled": true,
            }),
            Some(buffered),
        )
        .await?;
        Ok(dir)
    }

    pub(super) async fn page_downloads(
        &self,
        port: u16,
        target_id: &str,
        owner_id: &str,
    ) -> Option<PageDownloads> {
        let monitor = self.monitor.lock().await;
        let monitor = monitor
            .as_ref()
            .filter(|monitor| !monitor.task.is_finished())?;
        if self.last_port.load(std::sync::atomic::Ordering::Relaxed) != port
            || self.tab_owners.lock().await.owner_of(target_id) != Some(owner_id)
        {
            return None;
        }
        Some(PageDownloads {
            downloads: Arc::clone(&self.downloads),
            endpoint: monitor.endpoint.clone(),
            dir: monitor.download_dir.clone()?,
            owner_id: owner_id.to_owned(),
        })
    }

    pub async fn list_web_downloads(&self, owner_id: &str) -> Vec<WebDownloadInfo> {
        let entries = self.downloads.entries.lock().await;
        let mut owned: Vec<_> = entries
            .values()
            .filter(|entry| entry.owner_id.as_deref() == Some(owner_id))
            .collect();
        owned.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.changed_at));
        owned.into_iter().map(|entry| entry.info.clone()).collect()
    }

    pub async fn read_web_download(
        &self,
        owner_id: &str,
        id: &str,
        offset: u64,
        revision: Option<&str>,
    ) -> Result<FileChunk, WorkspaceError> {
        let (path, name) = {
            let entries = self.downloads.entries.lock().await;
            let entry = entries
                .get(id)
                .filter(|entry| entry.owner_id.as_deref() == Some(owner_id))
                .ok_or_else(download_missing)?;
            if entry.info.status != WebDownloadStatus::Completed {
                return Err(WorkspaceError::Io("浏览器下载尚未完成".into()));
            }
            (entry.path.clone(), entry.info.file_name.clone())
        };
        let mut chunk = read_file_chunk(&path, offset, revision).await?;
        chunk.file_name = name;
        Ok(chunk)
    }

    pub async fn remove_web_download(
        &self,
        owner_id: &str,
        id: &str,
    ) -> Result<(), WorkspaceError> {
        let endpoint = {
            let entries = self.downloads.entries.lock().await;
            let entry = entries
                .get(id)
                .filter(|entry| entry.owner_id.as_deref() == Some(owner_id))
                .ok_or_else(download_missing)?;
            (entry.info.status == WebDownloadStatus::Downloading).then(|| entry.endpoint.clone())
        };
        if let Some(endpoint) = endpoint {
            let result = async {
                let mut ws = connect_cdp_socket(&endpoint).await?;
                cdp_command(
                    &mut ws,
                    1,
                    "Browser.cancelDownload",
                    json!({ "guid": id }),
                    None,
                )
                .await
            }
            .await;
            let entries = self.downloads.entries.lock().await;
            if entries
                .get(id)
                .is_some_and(|entry| entry.info.status == WebDownloadStatus::Downloading)
            {
                result?;
            }
        }
        let removed = self.downloads.entries.lock().await.remove(id);
        if let Some(entry) = removed {
            remove_download_files(&entry.path).await;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "web_monitor_tests.rs"]
mod tests;
