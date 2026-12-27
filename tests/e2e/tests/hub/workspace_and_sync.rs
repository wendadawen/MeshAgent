//! 核心回归 E2E：显式 `StreamResync` 闭环、桌面端内置浏览器注册校验与受控 CDP 隔离代理。

use std::path::Path;
use std::time::Duration;

use crate::common::*;
use mesh_protocol::{ClientFrame, Command, ErrorCode, PROTOCOL_VERSION, Reply, ServerFrame};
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
async fn register_desktop_browser_validates_token_and_unregister() -> Result<(), String> {
    let data = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = running.connect("e2e-web").await?;

    // 1. 本机回环链路注册合法桌面内置浏览器回环调试端口与 Bearer 令牌。
    let reply = rpc(
        &pool,
        "e2e-web",
        Command::RegisterDesktopBrowser {
            port: 39_123,
            token: Some("desktop-browser-secret-token".into()),
        },
    )
    .await?;
    assert!(matches!(reply, Reply::Ok));

    // 2. 包含空白或控制字符的非法令牌必须被显式拒绝。
    pairing::assert_remote_code(
        &pool,
        "e2e-web",
        Command::RegisterDesktopBrowser {
            port: 39_124,
            token: Some("bad\r\ntoken".into()),
        },
        ErrorCode::InvalidInput,
    )
    .await?;

    // 3. 传 port=0 显式注销内置浏览器。
    let unregister = rpc(
        &pool,
        "e2e-web",
        Command::RegisterDesktopBrowser {
            port: 0,
            token: None,
        },
    )
    .await?;
    assert!(matches!(unregister, Reply::Ok));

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

    struct ProxyGuard(std::sync::Arc<WebCdpProxy>);
    impl Drop for ProxyGuard {
        fn drop(&mut self) {
            self.0.cleanup_all_tokens();
            self.0.shutdown_handle().notify_waiters();
        }
    }

    let mgr = WebPreviewManager::new(data.path().to_path_buf());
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
    mgr.shutdown().await;
    result
}
