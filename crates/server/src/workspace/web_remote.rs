//! 移动端/远端只读查看桌面端浏览器画面的 Hub 转发层：
//! 严格校验会话归属与参数边界、携带 Bearer 令牌调用本机 Electron CDP 隔离代理 `/mesh/snapshot`，
//! 桌面端离线或代理不可达时优雅降级返回 `available: false`。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::Utc;
use mesh_protocol::RemoteBrowserSnapshot;
use tokio::sync::{Semaphore, watch};

use crate::util::lock_unpoisoned;
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_http::cdp_http_request;

const DEFAULT_MAX_WIDTH: u32 = 960;
const MIN_MAX_WIDTH: u32 = 320;
const MAX_MAX_WIDTH: u32 = 1280;

const DEFAULT_QUALITY: u8 = 65;
const MIN_QUALITY: u8 = 30;
const MAX_QUALITY: u8 = 85;

// Electron 侧截屏单步超时 3s（回退路径合计约 3.5s+），服务端放宽至 6s 避免过早截断，
// 同时单次瞬态超时仅降级本次快照，绝不注销桌面端浏览器连接。
const REMOTE_SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(6000);
const MAX_CONCURRENT_SNAPSHOTS: usize = 2;
const MAX_IMAGE_BASE64_BYTES: usize = 512 * 1024;
const MAX_QUERY_ID_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SnapshotKey {
    owner: String,
    tab_id: Option<String>,
    max_width: u32,
    quality: u8,
}

#[derive(Debug, Clone)]
enum SnapshotOutcome {
    Ok(RemoteBrowserSnapshot),
    Unavailable,
    Io(String),
}

type SnapshotSlot = (u64, watch::Receiver<Option<SnapshotOutcome>>);

/// 远程网页快照并发防重状态：同一时刻相同参数的请求合并为单次上游抓取，
/// 并通过信号量限制不同标签并发抓取上限，避免压垮桌面端 Chromium。
pub(super) struct RemoteSnapshotState {
    inflight: StdMutex<HashMap<SnapshotKey, SnapshotSlot>>,
    next_id: AtomicU64,
    permits: Arc<Semaphore>,
}

impl Default for RemoteSnapshotState {
    fn default() -> Self {
        Self {
            inflight: StdMutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_SNAPSHOTS)),
        }
    }
}

struct InflightGuard<'a> {
    state: &'a RemoteSnapshotState,
    key: SnapshotKey,
    id: u64,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        let mut map = lock_unpoisoned(&self.state.inflight);
        if map
            .get(&self.key)
            .is_some_and(|(cur_id, _)| *cur_id == self.id)
        {
            map.remove(&self.key);
        }
    }
}

fn outcome_to_result(outcome: SnapshotOutcome) -> Result<RemoteBrowserSnapshot, WorkspaceError> {
    match outcome {
        SnapshotOutcome::Ok(snap) => Ok(snap),
        SnapshotOutcome::Unavailable => Ok(unavailable_snapshot()),
        SnapshotOutcome::Io(msg) => Err(WorkspaceError::Io(msg)),
    }
}

fn now_millis_i64() -> i64 {
    Utc::now().timestamp_millis()
}

fn unavailable_snapshot() -> RemoteBrowserSnapshot {
    RemoteBrowserSnapshot {
        available: false,
        tabs: Vec::new(),
        active_tab_id: None,
        title: String::new(),
        url: String::new(),
        mime_type: String::new(),
        image_base64: String::new(),
        width: 0,
        height: 0,
        captured_at: now_millis_i64(),
    }
}

fn validate_query_id<'a>(raw: &'a str, label: &str) -> Result<&'a str, WorkspaceError> {
    if raw.is_empty()
        || raw.len() > MAX_QUERY_ID_LEN
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(WorkspaceError::InvalidPath(format!("无效的{label}")));
    }
    Ok(raw)
}

fn percent_encode_query(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

fn is_allowed_image_mime(mime: &str) -> bool {
    matches!(mime, "image/jpeg" | "image/png" | "image/webp")
}

/// 向本机 Electron 桌面端代理请求指定会话（顶层 `owner_id`）的浏览器画面快照。
pub(super) async fn fetch_remote_snapshot(
    manager: &WebPreviewManager,
    owner_id: &str,
    tab_id: Option<&str>,
    max_width: Option<u32>,
    quality: Option<u8>,
) -> Result<RemoteBrowserSnapshot, WorkspaceError> {
    let owner = validate_query_id(owner_id, "会话归属 ID")?;
    let tab = match tab_id {
        Some(raw) => Some(validate_query_id(raw, "浏览器标签页 ID")?),
        None => None,
    };
    let clamped_width = max_width
        .unwrap_or(DEFAULT_MAX_WIDTH)
        .clamp(MIN_MAX_WIDTH, MAX_MAX_WIDTH);
    let clamped_quality = quality
        .unwrap_or(DEFAULT_QUALITY)
        .clamp(MIN_QUALITY, MAX_QUALITY);

    let Ok((port, token)) = manager.desktop_browser_upstream() else {
        return Ok(unavailable_snapshot());
    };
    fetch_with_dedup(
        manager.remote_snapshot_state(),
        port,
        token,
        SnapshotKey {
            owner: owner.to_owned(),
            tab_id: tab.map(str::to_owned),
            max_width: clamped_width,
            quality: clamped_quality,
        },
        REMOTE_SNAPSHOT_TIMEOUT,
    )
    .await
}

async fn fetch_with_dedup(
    state: &RemoteSnapshotState,
    port: u16,
    token: Option<String>,
    key: SnapshotKey,
    timeout: Duration,
) -> Result<RemoteBrowserSnapshot, WorkspaceError> {
    for _ in 0..2 {
        let role = {
            let mut map = lock_unpoisoned(&state.inflight);
            if let Some((_, rx)) = map.get(&key) {
                Err(rx.clone())
            } else {
                let id = state.next_id.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                map.insert(key.clone(), (id, rx));
                Ok((id, tx))
            }
        };
        match role {
            Err(mut rx) => {
                match tokio::time::timeout(timeout, rx.wait_for(Option::is_some)).await {
                    Ok(Ok(guard)) => {
                        if let Some(outcome) = guard.clone() {
                            return outcome_to_result(outcome);
                        }
                        return Ok(unavailable_snapshot());
                    }
                    Ok(Err(_)) => continue,
                    Err(_) => return Ok(unavailable_snapshot()),
                }
            }
            Ok((id, tx)) => {
                let guard = InflightGuard {
                    state,
                    key: key.clone(),
                    id,
                };
                let outcome =
                    run_single_snapshot_fetch(state, port, token.as_deref(), &key, timeout).await;
                let _ = tx.send(Some(outcome.clone()));
                drop(guard);
                return outcome_to_result(outcome);
            }
        }
    }
    Ok(unavailable_snapshot())
}

async fn run_single_snapshot_fetch(
    state: &RemoteSnapshotState,
    port: u16,
    token: Option<&str>,
    key: &SnapshotKey,
    timeout: Duration,
) -> SnapshotOutcome {
    let deadline = tokio::time::Instant::now() + timeout;
    let Ok(Ok(_permit)) =
        tokio::time::timeout_at(deadline, Arc::clone(&state.permits).acquire_owned()).await
    else {
        return SnapshotOutcome::Unavailable;
    };
    let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remain.is_zero() {
        return SnapshotOutcome::Unavailable;
    }

    let mut path = format!(
        "/mesh/snapshot?owner={}&maxWidth={}&quality={}",
        percent_encode_query(&key.owner),
        key.max_width,
        key.quality
    );
    if let Some(tid) = key.tab_id.as_deref() {
        path.push_str("&tabId=");
        path.push_str(&percent_encode_query(tid));
    }

    let (status, body) = match cdp_http_request("GET", port, token, &path, remain).await {
        Ok(resp) => resp,
        Err(WorkspaceError::Io(err)) => {
            tracing::debug!(
                owner_id = %key.owner,
                "拉取桌面端远程网页快照失败，降级本次快照（保留桌面端注册）: {err}"
            );
            return SnapshotOutcome::Unavailable;
        }
        Err(err) => return SnapshotOutcome::Io(err.to_string()),
    };

    if status != 200 {
        tracing::debug!(
            owner_id = %key.owner,
            status,
            "桌面端远程网页快照接口返回非 200，降级本次快照"
        );
        return SnapshotOutcome::Unavailable;
    }

    let snapshot: RemoteBrowserSnapshot = match serde_json::from_slice(&body) {
        Ok(snap) => snap,
        Err(err) => return SnapshotOutcome::Io(format!("解析远程网页快照失败: {err}")),
    };

    if snapshot.image_base64.len() > MAX_IMAGE_BASE64_BYTES {
        return SnapshotOutcome::Io(format!(
            "远程网页快照体积超过 {MAX_IMAGE_BASE64_BYTES} 字节上限"
        ));
    }
    if !snapshot.image_base64.is_empty() && !is_allowed_image_mime(&snapshot.mime_type) {
        return SnapshotOutcome::Io("远程网页快照返回不受支持的图片类型".into());
    }

    SnapshotOutcome::Ok(snapshot)
}

#[cfg(test)]
#[path = "web_remote_tests.rs"]
mod tests;
