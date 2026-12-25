//! 核心回归 E2E：显式 `StreamResync` 闭环、受控 CDP 隔离与文件上传安全校验。

use std::path::Path;
use std::time::Duration;

use crate::common::*;
use mesh_connector::ConnectorError;
use mesh_protocol::{
    ClientFrame, Command, ErrorCode, PROTOCOL_VERSION, ServerFrame, WebCdpNavAction,
};
use mesh_transport::{Channel, Dialer, Endpoint, MeshDialer};
use tokio::time::timeout;

async fn send_wire(ch: &dyn Channel, frame: &ClientFrame) -> Result<(), String> {
    let bytes = serde_json::to_vec(frame).map_err(|e| e.to_string())?;
    ch.send(bytes).await.map_err(|e| e.to_string())
}

async fn recv_wire(ch: &dyn Channel) -> Result<ServerFrame, String> {
    let raw = timeout(Duration::from_secs(5), ch.recv())
        .await
        .map_err(|_| "等待服务端帧超时".to_owned())?
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "服务端连接已提前关闭".to_owned())?;
    serde_json::from_slice(&raw).map_err(|e| e.to_string())
}

#[tokio::test]
async fn ahead_since_seq_receives_explicit_stream_resync_frame() -> Result<(), String> {
    let data = temp_dir()?;
    let work = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = running.connect("e2e-resync").await?;

    let _session_id = create_session(&pool, "e2e-resync", work.path()).await?;

    // 模拟重连端持有超前游标（例如清库重建后旧客户端重连），服务端必须下发显式 StreamResync 帧。
    let ch = MeshDialer
        .connect(&Endpoint::LanWs {
            url: running.ws_url().to_owned(),
            expected_pub_key: Some(running.pub_key().to_owned()),
        })
        .await
        .map_err(|e| format!("直连 Hub 失败: {e}"))?;
    send_wire(
        ch.as_ref(),
        &ClientFrame::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: Some(running.token().to_owned()),
            since_seq: Some(99_999),
        },
    )
    .await?;

    let welcome = recv_wire(ch.as_ref()).await?;
    let ServerFrame::Welcome { latest_seq, .. } = welcome else {
        return Err(format!("首帧应为 Welcome，实际: {welcome:?}"));
    };
    let next = recv_wire(ch.as_ref()).await?;
    assert_eq!(
        next,
        ServerFrame::StreamResync { latest_seq },
        "超前游标必须收到显式 StreamResync 帧且携带权威最新水位"
    );

    let _ = ch.close().await;
    let _ = pool.disconnect("e2e-resync").await;
    running.shutdown_async().await;
    Ok(())
}

#[tokio::test]
async fn owned_cdp_enforces_ownership_and_blocks_sensitive_upload() -> Result<(), String> {
    let data = temp_dir()?;
    let work = temp_dir()?;
    std::fs::write(work.path().join(".env"), "SECRET=1").map_err(|e| e.to_string())?;
    std::fs::write(work.path().join("safe.txt"), "ok").map_err(|e| e.to_string())?;

    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = running.connect("e2e-web").await?;
    let session_id = create_session(&pool, "e2e-web", work.path()).await?;

    // 1. 未附着标签的 CDP 控制指令全部走 cdp_*_owned 并显式拒绝。
    for cmd in [
        Command::WebCdpResize {
            tab_id: "unattached-tab".into(),
            width: 800,
            height: 600,
            device_scale_factor: None,
            mobile: None,
        },
        Command::WebCdpNavigate {
            tab_id: "unattached-tab".into(),
            action: WebCdpNavAction::Reload,
        },
        Command::WebCdpFrameAck {
            tab_id: "unattached-tab".into(),
            frame_id: 1,
        },
    ] {
        let err = pool
            .send_command("e2e-web", cmd)
            .await
            .expect_err("未附着标签的控制操作必须失败");
        assert!(
            matches!(err, ConnectorError::Remote(ref p) if p.code == ErrorCode::InvalidInput || p.code == ErrorCode::Workspace),
            "期望远端显式拒绝，实际: {err}"
        );
    }

    // 2. WebCdpSetFileInput 先校验活跃会话与附着归属，未附着标签一律返回 InvalidInput。
    let outside = temp_dir()?;
    std::fs::write(outside.path().join("outside-secret.txt"), "top-secret")
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        outside.path().join("outside-secret.txt"),
        work.path().join("escape.txt"),
    )
    .map_err(|e| e.to_string())?;

    for bad_path in [".env", "escape.txt", "missing-file.txt"] {
        pairing::assert_remote_code(
            &pool,
            "e2e-web",
            Command::WebCdpSetFileInput {
                tab_id: "unattached-tab".into(),
                session_id: session_id.clone(),
                backend_node_id: 1,
                paths: vec![bad_path.into()],
            },
            ErrorCode::InvalidInput,
        )
        .await?;
    }

    // 直接验证异步上传路径策略：放行工作区内外用户文件（含 .env 与外部软链），仅拦截 Hub 内部运行态文件。
    for allowed in ["safe.txt", ".env", "escape.txt"] {
        #[cfg(not(unix))]
        if allowed == "escape.txt" {
            continue;
        }
        assert!(
            mesh_server::workspace::web_dialog::validate_file_input_paths_async(
                work.path().to_path_buf(),
                data.path().to_path_buf(),
                vec![allowed.into()],
                None,
            )
            .await
            .is_ok(),
            "用户文件应允许上传: {allowed}"
        );
    }
    let hub_db = data.path().join("mesh.db").to_string_lossy().into_owned();
    assert!(
        mesh_server::workspace::web_dialog::validate_file_input_paths_async(
            work.path().to_path_buf(),
            data.path().to_path_buf(),
            vec![hub_db],
            None,
        )
        .await
        .is_err(),
        "上传校验必须拦截 Hub 内部数据库"
    );

    // 3. 归档会话后，WebBrowserClose / WebCdpCloseTab 均须返回 SessionArchived。
    let _ = rpc(
        &pool,
        "e2e-web",
        Command::ArchiveSession {
            session_id: session_id.clone(),
            archived: true,
        },
    )
    .await?;
    for archived_cmd in [
        Command::WebBrowserClose {
            session_id: session_id.clone(),
        },
        Command::WebCdpCloseTab {
            port: 9222,
            target_id: "t-1".into(),
            session_id: session_id.clone(),
        },
    ] {
        pairing::assert_remote_code(&pool, "e2e-web", archived_cmd, ErrorCode::SessionArchived)
            .await?;
    }

    let _ = pool.disconnect("e2e-web").await;
    running.shutdown_async().await;
    Ok(())
}

#[tokio::test]
async fn cdp_proxy_blocks_cross_session_and_uses_token_file() -> Result<(), String> {
    use mesh_server::workspace::{WebCdpProxy, WebPreviewManager};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let data = temp_dir()?;
    let parent_id = "sess-parent-web";

    // WebCdpProxy 跨会话 WS 握手拒绝、令牌吊销与无明文 argv 令牌文件。
    // 通过 RAII 守卫与内部 async 块确保任意早退或断言失败均释放代理端口、令牌文件与后台浏览器。
    struct ProxyGuard(std::sync::Arc<WebCdpProxy>);
    impl Drop for ProxyGuard {
        fn drop(&mut self) {
            self.0.cleanup_all_tokens();
            self.0.shutdown_handle().notify_waiters();
        }
    }

    let (tx, _) = tokio::sync::broadcast::channel(8);
    let mgr = WebPreviewManager::new(data.path().to_path_buf(), tx);
    let proxy = ProxyGuard(
        WebCdpProxy::start(mgr.clone())
            .await
            .map_err(|e| e.to_string())?,
    );

    let result = async {
        let ep_a = proxy.0.endpoint_for_owner(parent_id);
        let ep_b = proxy.0.endpoint_for_owner("sess-other");
        let rest_a = ep_a
            .strip_prefix("http://127.0.0.1:")
            .ok_or("ep_a 格式错误")?;
        let (port_str, tok_a) = rest_a.split_once('/').ok_or("ep_a 缺少令牌")?;
        let tok_b = ep_b.rsplit('/').next().ok_or("ep_b 缺少令牌")?;
        let port: u16 = port_str.parse().map_err(|_| "端口解析失败")?;

        let send_raw = |req: String| async move {
            let mut s = TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|e| e.to_string())?;
            s.write_all(req.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; 512];
            let n = timeout(Duration::from_secs(2), s.read(&mut buf))
                .await
                .map_err(|_| "proxy 响应超时".to_owned())?
                .map_err(|e| e.to_string())?;
            Ok::<String, String>(String::from_utf8_lossy(&buf[..n]).into_owned())
        };

        // 跨会话尝试 WS 握手连接未归属自己的页面必须返回 403。
        let ws_cross = send_raw(format!(
            "GET /{tok_b}/devtools/page/target-of-a HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ))
        .await?;
        assert!(
            ws_cross.starts_with("HTTP/1.1 403"),
            "跨会话页面 WS 必须 403，实际: {ws_cross}"
        );

        // 吊销后同会话令牌立即 403。
        proxy.0.revoke_owner(parent_id);
        let revoked_http = send_raw(format!(
            "GET /{tok_a}/json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
        ))
        .await?;
        assert!(
            revoked_http.starts_with("HTTP/1.1 403"),
            "吊销后必须 403，实际: {revoked_http}"
        );

        // mcp_for_owner 不得将令牌放入 argv，应通过私有令牌文件环境变量传递。
        let mcp = proxy
            .0
            .mcp_for_owner("sess-other", data.path())
            .ok_or("mcp_for_owner 返回 None")?;
        assert!(mcp.args.iter().all(|a| !a.contains(tok_b)));
        assert!(
            mcp.env
                .iter()
                .any(|(k, v)| k == "MESH_BROWSER_CDP_TOKEN_FILE" && Path::new(v).is_file())
        );
        Ok::<(), String>(())
    }
    .await;

    drop(proxy);
    mgr.shutdown_all().await;
    result
}
