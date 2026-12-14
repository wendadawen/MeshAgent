use super::*;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

async fn fixture() -> (WebPreviewManager, TcpListener, u16, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = std::env::temp_dir().join(format!("mesh-web-race-{}", Uuid::new_v4()));
    let manager = WebPreviewManager::new(dir, broadcast::channel(8).0);
    let endpoint = format!("ws://127.0.0.1:{port}/devtools/browser/test");
    manager.last_port.store(port, Ordering::Relaxed);
    manager
        .tab_owners
        .lock()
        .await
        .select_browser(&endpoint, &[]);
    (manager, listener, port, endpoint)
}

#[tokio::test]
async fn newest_attach_wins_and_stale_detach_or_failed_handshake_preserves_stream() {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (mgr, listener, port, _) = fixture().await;
        let url = format!("ws://127.0.0.1:{port}/devtools/page/tab");
        mgr.tab_owners.lock().await.register("tab", "root", None);
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        let vp = CdpViewport::from_request(800, 600, None, None);
        let attach = |conn| mgr.cdp_attach(conn, "root", "root", "stream", &url, vp);
        let first = attach(old);
        tokio::pin!(first);
        let _stalled = tokio::select! {
            socket = listener.accept() => socket.unwrap(),
            _ = &mut first => panic!("握手尚未放行"),
        };
        let (result, _live) = tokio::join!(attach(new), async {
            let (socket, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(socket).await.unwrap()
        });
        result.unwrap();
        assert!(first.await.is_err());
        mgr.cdp_detach_for_conn(old, "stream").await;
        assert!(mgr.cdp_resize("stream", vp).await.is_ok());

        let pending = attach(old);
        tokio::pin!(pending);
        let _other = tokio::select! {
            socket = listener.accept() => socket.unwrap(),
            _ = &mut pending => panic!("握手尚未放行"),
        };
        mgr.cdp_detach_for_conn(old, "stream").await;
        assert!(pending.await.is_err());
        assert!(mgr.cdp_resize("stream", vp).await.is_ok());
        drop(listener);
        assert!(attach(old).await.is_err());
        assert_eq!(mgr.cdp_tabs.lock().await["stream"].conn_id, new);
        assert!(mgr.cdp_resize("stream", vp).await.is_ok());
        mgr.cdp_detach_for_conn(new, "stream").await;
        assert!(mgr.cdp_tabs.lock().await.is_empty());
        std::fs::remove_dir_all(&mgr.data_dir).unwrap();
    })
    .await
    .unwrap();
}

async fn request(listener: &TcpListener, path: &str) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        header.push(socket.read_u8().await.unwrap());
    }
    let req = String::from_utf8(header).unwrap();
    assert!(
        req.split_whitespace().nth(1).unwrap().starts_with(path),
        "{req}"
    );
    socket
}

async fn respond(listener: &TcpListener, path: &str, status: u16, body: &str) {
    reply(request(listener, path).await, status, body).await;
}

async fn reply(mut socket: TcpStream, status: u16, body: &str) {
    let response = format!(
        "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn archive_during_create_invalidates_owner_and_retries_failed_close() {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (mgr, listener, port, endpoint) = fixture().await;
        let version = serde_json::json!({"webSocketDebuggerUrl": endpoint}).to_string();
        let target = serde_json::json!({
            "id":"late", "type":"page", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/late")
        }).to_string();
        let server = async {
            respond(&listener, "/json/version", 200, &version).await;
            let new_page = request(&listener, "/json/new").await;
            // 创建流程已持有浏览器锁；归档必须先撤权，不能等待该锁。
            mgr.close_tabs_for_owner("root").await;
            reply(new_page, 200, &target).await;
            respond(&listener, "/json/version", 200, &version).await;
            respond(&listener, "/json/close/late", 500, "").await;
            respond(&listener, "/json/list", 200, r#"[{"id":"late"}]"#).await;
            assert_eq!(TabOwnership::load(&mgr.data_dir).closing_ids(None), ["late"]);
            respond(&listener, "/json/version", 200, &version).await;
            respond(&listener, "/json/close/late", 200, "Target is closing").await;
        };
        let (result, ()) = tokio::join!(mgr.cdp_new_tab(port, Some("https://example.test"), "root"), server);
        assert!(result.is_err());
        let book = TabOwnership::load(&mgr.data_dir);
        assert_eq!(book.owner_of("late"), None);
        assert!(book.pending_restore().is_empty());
        assert!(book.closing_ids(None).is_empty());
        std::fs::remove_dir_all(&mgr.data_dir).unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn unconfirmed_close_survives_restart_until_disappearance() {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (mgr, listener, _, endpoint) = fixture().await;
        let version = serde_json::json!({"webSocketDebuggerUrl": endpoint}).to_string();
        mgr.tab_owners
            .lock()
            .await
            .register("old", "root", Some("https://a.test"));
        let server = async {
            for _ in 0..3 {
                respond(&listener, "/json/version", 503, "").await;
            }
        };
        tokio::join!(mgr.close_tabs_for_owner("root"), server);
        let restored = WebPreviewManager::new(mgr.data_dir.clone(), broadcast::channel(8).0);
        let owners = restored.tab_owners.lock().await;
        assert_eq!(owners.closing_ids(None), ["old"]);
        assert!(owners.owner_of("old").is_none());
        assert!(owners.pending_restore().is_empty());
        drop(owners);
        let server = async {
            respond(&listener, "/json/version", 200, &version).await;
            respond(&listener, "/json/close/old", 404, "").await;
            respond(&listener, "/json/list", 200, "[]").await;
        };
        tokio::join!(restored.close_tabs_for_owner("root"), server);
        assert!(
            TabOwnership::load(&mgr.data_dir)
                .closing_ids(None)
                .is_empty()
        );
        std::fs::remove_dir_all(&mgr.data_dir).unwrap();
    })
    .await
    .unwrap();
}
