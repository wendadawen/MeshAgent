use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn request_header(socket: &mut TcpStream) -> String {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
        request.push(socket.read_u8().await.unwrap());
    }
    String::from_utf8(request).unwrap()
}

#[tokio::test]
async fn attach_retries_http_500_using_current_owned_page() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("ws://127.0.0.1:{port}/devtools/page/target-a");
        let list = serde_json::json!([{
            "id": "target-a", "type": "page", "title": "测试页", "url": "about:blank",
            "webSocketDebuggerUrl": url,
        }]).to_string();
        let browser_url = format!("ws://127.0.0.1:{port}/devtools/browser/current");
        let version = serde_json::json!({"webSocketDebuggerUrl": browser_url}).to_string();
        let serve = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            assert!(request_header(&mut first).await.starts_with("GET /devtools/page/target-a"));
            first.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            drop(first);
            let (mut discovery, _) = listener.accept().await.unwrap();
            assert!(request_header(&mut discovery).await.starts_with("GET /json/list"));
            discovery.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{list}", list.len()).as_bytes()).await.unwrap();
            drop(discovery);
            let (mut instance, _) = listener.accept().await.unwrap();
            assert!(request_header(&mut instance).await.starts_with("GET /json/version"));
            instance.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{version}",version.len()).as_bytes()).await.unwrap();
            drop(instance);
            let (retry, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(retry).await.unwrap();
        });
        let dir = std::env::temp_dir().join(format!("mesh-cdp-connect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let (tx, _) = broadcast::channel(8);
        let manager = WebPreviewManager::new(dir.clone(), tx);
        manager.last_port.store(port, Ordering::Relaxed);
        {
            let mut tabs = manager.tab_owners.lock().await;
            tabs.select_browser(&browser_url, true, &[]);
            tabs.register("target-a", "owner-a", None);
        }
        let endpoint = url.parse::<Uri>().unwrap();
        let connected = manager.connect_target_socket("owner-a", &url, &endpoint).await;
        assert!(connected.is_ok());
        drop(connected);
        serve.await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }).await.unwrap();
}
