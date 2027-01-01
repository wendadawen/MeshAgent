//! `web_remote` 远程网页快照超时协调、并发防重与故障隔离单元测试。

use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;

use mesh_protocol::RemoteBrowserTab;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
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
            crashed: false,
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

        let (res, ()) = tokio::join!(fetch_remote_snapshot(&mgr, "s1", None, None, None), serve);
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
    assert!(mgr.desktop_browser_upstream().is_ok());
}

#[tokio::test]
async fn deduplicates_concurrent_identical_snapshot_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let first_arrived = Arc::new(Notify::new());
    let first_arrived_srv = Arc::clone(&first_arrived);
    let release = Arc::new(Notify::new());
    let release_srv = Arc::clone(&release);

    let body = serde_json::to_vec(&RemoteBrowserSnapshot {
        available: true,
        tabs: vec![],
        active_tab_id: Some("tab-1".into()),
        title: "Shared".into(),
        url: "https://example.com".into(),
        mime_type: "image/jpeg".into(),
        image_base64: "AQID".into(),
        width: 640,
        height: 360,
        captured_at: 42,
    })
    .expect("serialize");

    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let _ = sock.read(&mut [0u8; 1024]).await;
            first_arrived_srv.notify_waiters();
            release_srv.notified().await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        }
    });

    let mgr = test_manager();
    mgr.register_desktop_browser(Uuid::new_v4(), port, None)
        .expect("register");
    let (m1, m2, m3) = (mgr.clone(), mgr.clone(), mgr.clone());
    let f1 = tokio::spawn(async move {
        fetch_remote_snapshot(&m1, "sess-1", Some("tab-1"), Some(800), Some(60)).await
    });
    first_arrived.notified().await;
    let f2 = tokio::spawn(async move {
        fetch_remote_snapshot(&m2, "sess-1", Some("tab-1"), Some(800), Some(60)).await
    });
    let f3 = tokio::spawn(async move {
        fetch_remote_snapshot(&m3, "sess-1", Some("tab-1"), Some(800), Some(60)).await
    });
    tokio::task::yield_now().await;
    release.notify_waiters();
    let (r1, r2, r3) = tokio::join!(f1, f2, f3);
    let s1 = r1.expect("j1").expect("s1");
    let s2 = r2.expect("j2").expect("s2");
    let s3 = r3.expect("j3").expect("s3");
    assert!(s1.available && s1 == s2 && s2 == s3);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn transient_timeout_does_not_poison_desktop_browser_registration() {
    assert!(REMOTE_SNAPSHOT_TIMEOUT >= Duration::from_millis(5500));
    assert!(REMOTE_SNAPSHOT_TIMEOUT <= Duration::from_millis(6500));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seq = Arc::new(AtomicUsize::new(0));
    let seq_srv = Arc::clone(&seq);
    let (hang_tx, hang_rx) = tokio::sync::oneshot::channel::<()>();
    let hang_tx = Arc::new(StdMutex::new(Some(hang_tx)));
    let body = serde_json::to_vec(&RemoteBrowserSnapshot {
        available: true,
        tabs: vec![],
        active_tab_id: None,
        title: "Recovered".into(),
        url: "https://example.com".into(),
        mime_type: "image/jpeg".into(),
        image_base64: "AQID".into(),
        width: 320,
        height: 240,
        captured_at: 99,
    })
    .expect("serialize");

    let server = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let n = seq_srv.fetch_add(1, Ordering::SeqCst);
            let _ = sock.read(&mut [0u8; 1024]).await;
            if n == 0 {
                if let Some(tx) = lock_unpoisoned(&hang_tx).take() {
                    let _ = tx.send(());
                }
                let _ = sock.read_u8().await;
                continue;
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        }
    });

    let mgr = test_manager();
    mgr.register_desktop_browser(Uuid::new_v4(), port, None)
        .expect("register");
    let key = SnapshotKey {
        owner: "sess-t".into(),
        tab_id: None,
        max_width: 640,
        quality: 60,
    };
    let first = fetch_with_dedup(
        mgr.remote_snapshot_state(),
        port,
        None,
        key.clone(),
        Duration::from_millis(80),
    )
    .await
    .expect("timeout should degrade");
    let _ = hang_rx.await;
    assert!(!first.available);
    assert!(
        mgr.desktop_browser_upstream().is_ok(),
        "瞬态截屏超时不得清除桌面端浏览器注册"
    );

    let second = fetch_with_dedup(
        mgr.remote_snapshot_state(),
        port,
        None,
        key,
        Duration::from_secs(1),
    )
    .await
    .expect("second call should recover");
    assert!(second.available);
    assert_eq!(second.title, "Recovered");
    server.abort();
}
