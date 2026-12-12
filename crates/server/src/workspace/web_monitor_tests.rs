use super::*;
use tokio::net::TcpListener;
use tokio::sync::broadcast;

#[tokio::test]
async fn downloads_are_owner_scoped_and_cancel_cleans_staging() -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let endpoint = format!("ws://127.0.0.1:{port}/devtools/browser/fixture");
        let (tx, _) = broadcast::channel(8);
        let data = std::env::temp_dir().join(format!("mesh-web-download-{}", uuid::Uuid::new_v4()));
        let manager = WebPreviewManager::new(data.clone(), tx);
        tokio::fs::create_dir_all(&manager.download_dir)
            .await
            .map_err(|e| e.to_string())?;
        let dir = tokio::fs::canonicalize(&manager.download_dir)
            .await
            .map_err(|e| e.to_string())?;
        let artifact = dir.join("fixture");
        tokio::fs::write(artifact.with_extension("crdownload"), b"partial")
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(
            manager
                .downloads
                .begin("fixture", &endpoint, &dir, None, "report.zip")
                .await,
            Some(false)
        );
        assert_eq!(
            manager
                .downloads
                .begin("fixture", &endpoint, &dir, Some("owner-a"), "report.zip")
                .await,
            Some(true)
        );
        assert_eq!(
            manager
                .downloads
                .begin("fixture", &endpoint, &dir, Some("owner-b"), "report.zip")
                .await,
            None
        );
        manager
            .downloads
            .progress(
                &endpoint,
                &json!({
                    "guid": "fixture", "state": "inProgress", "receivedBytes": 7, "totalBytes": 25,
                }),
            )
            .await;
        let files = manager.list_web_downloads("owner-a").await;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].received_bytes, 7);
        assert_eq!(files[0].total_bytes, 25);
        assert!(manager.list_web_downloads("owner-b").await.is_empty());
        assert!(
            manager
                .remove_web_download("owner-b", "fixture")
                .await
                .is_err()
        );
        assert!(
            manager
                .read_web_download("owner-a", "fixture", 0, None)
                .await
                .is_err()
        );

        let browser = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let command: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(command["method"], "Browser.cancelDownload");
            assert_eq!(command["params"]["guid"], "fixture");
            ws.send(Message::Text(
                json!({ "id": command["id"], "result": {} })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });
        manager
            .remove_web_download("owner-a", "fixture")
            .await
            .map_err(|e| e.to_string())?;
        browser.await.map_err(|e| e.to_string())?;
        assert!(!artifact.with_extension("crdownload").exists());
        assert!(manager.list_web_downloads("owner-a").await.is_empty());
        let _ = tokio::fs::remove_dir_all(data).await;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tokio::test]
async fn monitor_attributes_opener_popups_including_initial_discover_and_ignores_unknown()
-> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let endpoint = format!("ws://127.0.0.1:{port}/devtools/browser/monitor-fixture");
        let (tx, mut rx) = broadcast::channel(16);
        let data = std::env::temp_dir().join(format!("mesh-web-mon-{}", uuid::Uuid::new_v4()));
        let manager = WebPreviewManager::new(data.clone(), tx);
        {
            let mut owners = manager.tab_owners.lock().await;
            owners.select_browser(&endpoint, false, &[]);
            owners.register("t-a", "root-a", Some("https://a.test"));
            owners.register("t-b", "root-b", Some("https://b.test"));
        }

        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let browser = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let req = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let cmd: Value = serde_json::from_str(&req).unwrap();
            assert_eq!(cmd["method"], "Target.setDiscoverTargets");
            // 握手回复前下发的初始目标事件，包含无 url 的 opener 弹窗与无来源页。
            for ev in [
                json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": {
                        "targetId": "t-init-pop", "type": "page", "openerId": "t-a"
                    }}
                }),
                json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": {
                        "targetId": "t-unknown", "type": "page", "url": "https://ext.test"
                    }}
                }),
            ] {
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }
            ws.send(Message::Text(
                json!({ "id": cmd["id"], "result": {} }).to_string().into(),
            ))
            .await
            .unwrap();
            // 握手后下发 rel="noopener"（仅 openerFrameId）及未知来源弹窗。
            for ev in [
                json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": {
                        "targetId": "t-noopener", "type": "page",
                        "url": "https://b.test/popup", "openerFrameId": "t-b"
                    }}
                }),
                json!({
                    "method": "Target.targetCreated",
                    "params": { "targetInfo": {
                        "targetId": "t-ext-pop", "type": "page",
                        "url": "https://ext.test/popup", "openerId": "t-unknown"
                    }}
                }),
            ] {
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }
            let _ = done_rx.await;
        });

        manager
            .ensure_monitor(&endpoint, false)
            .await
            .map_err(|e| e.to_string())?;

        let mut seen = Vec::new();
        while seen.len() < 2 {
            let env = rx.recv().await.map_err(|e| e.to_string())?;
            if let Event::WebTargetsChanged {
                owner_id,
                active_target_id,
            } = env.event
            {
                seen.push((owner_id, active_target_id));
            }
        }
        assert!(seen.contains(&("root-a".into(), Some("t-init-pop".into()))));
        assert!(seen.contains(&("root-b".into(), Some("t-noopener".into()))));

        {
            let owners = manager.tab_owners.lock().await;
            assert_eq!(owners.owner_of("t-init-pop"), Some("root-a"));
            assert_eq!(owners.owner_of("t-noopener"), Some("root-b"));
            assert_eq!(owners.owner_of("t-unknown"), None);
            assert_eq!(owners.owner_of("t-ext-pop"), None);
        }

        let _ = done_tx.send(());
        manager.monitor.lock().await.take();
        browser.await.map_err(|e| e.to_string())?;
        let _ = tokio::fs::remove_dir_all(data).await;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}
