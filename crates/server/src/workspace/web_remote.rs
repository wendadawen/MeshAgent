//! 移动端/远端只读查看桌面端浏览器画面的 Hub 转发层：
//! 严格校验会话归属与参数边界、携带 Bearer 令牌调用本机 Electron CDP 隔离代理 `/mesh/snapshot`，
//! 桌面端离线或代理不可达时优雅降级返回 `available: false`。

use std::time::Duration;

use chrono::Utc;
use mesh_protocol::RemoteBrowserSnapshot;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web::WebPreviewManager;
use crate::workspace::web_http::cdp_http_request;

const DEFAULT_MAX_WIDTH: u32 = 960;
const MIN_MAX_WIDTH: u32 = 320;
const MAX_MAX_WIDTH: u32 = 1280;

const DEFAULT_QUALITY: u8 = 65;
const MIN_QUALITY: u8 = 30;
const MAX_QUALITY: u8 = 85;

const REMOTE_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_IMAGE_BASE64_BYTES: usize = 512 * 1024;
const MAX_QUERY_ID_LEN: usize = 128;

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

    let mut path = format!(
        "/mesh/snapshot?owner={}&maxWidth={clamped_width}&quality={clamped_quality}",
        percent_encode_query(owner)
    );
    if let Some(tid) = tab {
        path.push_str("&tabId=");
        path.push_str(&percent_encode_query(tid));
    }

    let (status, body) = match cdp_http_request(
        "GET",
        port,
        token.as_deref(),
        &path,
        REMOTE_SNAPSHOT_TIMEOUT,
    )
    .await
    {
        Ok(resp) => resp,
        Err(WorkspaceError::Io(err)) => {
            tracing::debug!(
                owner_id = owner,
                "拉取桌面端远程网页快照失败，降级为离线: {err}"
            );
            return Ok(unavailable_snapshot());
        }
        Err(err) => return Err(err),
    };

    if status != 200 {
        tracing::debug!(
            owner_id = owner,
            status,
            "桌面端远程网页快照接口返回非 200，降级为离线"
        );
        return Ok(unavailable_snapshot());
    }

    let snapshot: RemoteBrowserSnapshot = serde_json::from_slice(&body)
        .map_err(|err| WorkspaceError::Io(format!("解析远程网页快照失败: {err}")))?;

    if snapshot.image_base64.len() > MAX_IMAGE_BASE64_BYTES {
        return Err(WorkspaceError::Io(format!(
            "远程网页快照体积超过 {MAX_IMAGE_BASE64_BYTES} 字节上限"
        )));
    }
    if !snapshot.image_base64.is_empty() && !is_allowed_image_mime(&snapshot.mime_type) {
        return Err(WorkspaceError::Io(
            "远程网页快照返回不受支持的图片类型".into(),
        ));
    }

    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use mesh_protocol::RemoteBrowserTab;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    use super::*;

    fn test_manager() -> WebPreviewManager {
        WebPreviewManager::new(PathBuf::from("/tmp/meshagent-web-remote-test"))
    }

    #[tokio::test]
    async fn returns_unavailable_when_desktop_not_connected() {
        let mgr = test_manager();
        let snap = fetch_remote_snapshot(&mgr, "sess-1", None, None, None)
            .await
            .expect("未连接不应报错");
        assert!(!snap.available);
        assert!(snap.tabs.is_empty());
        assert!(snap.active_tab_id.is_none());
        assert!(snap.image_base64.is_empty());
    }

    #[tokio::test]
    async fn forwards_auth_query_clamps_and_parses_snapshot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let expected_token = "secret-token-256";
        let mgr = test_manager();
        mgr.register_desktop_browser(Uuid::new_v4(), port, Some(expected_token.into()))
            .expect("register");

        let payload = RemoteBrowserSnapshot {
            available: true,
            tabs: vec![RemoteBrowserTab {
                id: "tab-2".into(),
                title: "控制台".into(),
                url: "https://example.com/app".into(),
                active: true,
            }],
            active_tab_id: Some("tab-2".into()),
            title: "控制台".into(),
            url: "https://example.com/app".into(),
            mime_type: "image/jpeg".into(),
            image_base64: "AQID".into(),
            width: 800,
            height: 600,
            captured_at: 1_700_000_000_000,
        };
        let body = serde_json::to_vec(&payload).expect("serialize");
        let body_clone = body.clone();

        let serve = async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = vec![0u8; 2048];
            let n = sock.read(&mut req_buf).await.expect("read");
            let req = String::from_utf8_lossy(&req_buf[..n]).into_owned();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_clone.len()
            );
            sock.write_all(head.as_bytes()).await.expect("write head");
            sock.write_all(&body_clone).await.expect("write body");
            req
        };

        // 传入越界 max_width=4096 和 quality=10，校验自动钳制到 1280 与 30。
        let (res, raw_req) = tokio::join!(
            fetch_remote_snapshot(&mgr, "owner_1", Some("tab-2"), Some(4096), Some(10)),
            serve
        );
        let snap = res.expect("snapshot");
        assert!(raw_req.starts_with(
            "GET /mesh/snapshot?owner=owner_1&maxWidth=1280&quality=30&tabId=tab-2 HTTP/1.1\r\n"
        ));
        assert!(raw_req.contains(&format!("Authorization: Bearer {expected_token}\r\n")));
        assert_eq!(snap, payload);
    }

    #[tokio::test]
    async fn rejects_oversized_base64_and_invalid_mime() {
        for (mime, b64) in [
            ("image/jpeg", "A".repeat(MAX_IMAGE_BASE64_BYTES + 1)),
            ("image/svg+xml", "PHN2Zz48L3N2Zz4=".into()),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let mgr = test_manager();
            mgr.register_desktop_browser(Uuid::new_v4(), port, None)
                .expect("register");

            let body = serde_json::to_vec(&RemoteBrowserSnapshot {
                available: true,
                tabs: vec![],
                active_tab_id: None,
                title: String::new(),
                url: String::new(),
                mime_type: mime.into(),
                image_base64: b64,
                width: 100,
                height: 100,
                captured_at: 1,
            })
            .expect("serialize");

            let serve = async move {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let _ = sock.read(&mut [0u8; 1024]).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(head.as_bytes()).await.expect("write head");
                sock.write_all(&body).await.expect("write body");
            };

            let (res, ()) =
                tokio::join!(fetch_remote_snapshot(&mgr, "s1", None, None, None), serve);
            assert!(res.is_err(), "应拦截非法或超限快照: mime={mime}");
        }
    }

    #[tokio::test]
    async fn rejects_invalid_owner_and_tab_id_params() {
        let mgr = test_manager();
        for bad_owner in ["", "bad\r\nX-Inject: 1", "../etc", "a b", &"x".repeat(129)] {
            let err = fetch_remote_snapshot(&mgr, bad_owner, None, None, None)
                .await
                .expect_err("非法 owner 必须报错");
            assert!(matches!(err, WorkspaceError::InvalidPath(_)));
        }
        for bad_tab in ["", "tab\r\n", "tab&owner=other", "../x", &"t".repeat(129)] {
            let err = fetch_remote_snapshot(&mgr, "sess-1", Some(bad_tab), None, None)
                .await
                .expect_err("非法 tab_id 必须报错");
            assert!(matches!(err, WorkspaceError::InvalidPath(_)));
        }
    }

    #[tokio::test]
    async fn degrades_gracefully_when_upstream_port_unreachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let mgr = test_manager();
        mgr.register_desktop_browser(Uuid::new_v4(), port, None)
            .expect("register");

        let snap = fetch_remote_snapshot(&mgr, "sess-1", None, None, None)
            .await
            .expect("上游不可达应优雅降级而非报错");
        assert!(!snap.available);
        assert!(snap.tabs.is_empty());
    }
}
