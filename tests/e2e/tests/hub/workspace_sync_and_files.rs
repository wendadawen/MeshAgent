//! 工作区与同步端到端回归：显式 `StreamResync`、桌面内置浏览器注册与 CDP 隔离代理、文件完整下载与敏感路径边界。

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use mesh_protocol::{
    ClientFrame, Command, ErrorCode, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame,
};
use mesh_transport::{Channel, Dialer, Endpoint, MeshDialer};
use tokio::time::timeout;

use crate::common::*;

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

        let ws_cross = send_raw(format!(
            "GET /{tok_b}/devtools/page/target-of-a HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        ))
        .await?;
        assert!(
            ws_cross.starts_with("HTTP/1.1 403"),
            "跨会话页面 WS 必须 403，实际: {ws_cross}"
        );

        proxy.0.revoke_owner(parent_id);
        let revoked_http = send_raw(format!(
            "GET /{tok_a}/json/list HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
        ))
        .await?;
        assert!(
            revoked_http.starts_with("HTTP/1.1 403"),
            "吊销后必须 403，实际: {revoked_http}"
        );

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

fn preview(session: &str, path: &str) -> Command {
    Command::WorkspaceReadFile {
        session_id: session.into(),
        path: path.into(),
    }
}

fn chunk(session: &str, path: &str, offset: u64, revision: Option<String>) -> Command {
    Command::WorkspaceReadFileChunk {
        session_id: session.into(),
        path: path.into(),
        offset,
        revision,
    }
}

async fn assert_legacy_share_rejected(
    running: &Running,
    session_id: &str,
    path: &str,
) -> Result<(), String> {
    let reply = pairing::raw_authenticated_request(
        running.ws_url(),
        running.pub_key(),
        running.token(),
        serde_json::json!({
            "type": "workspace_set_file_shared",
            "session_id": session_id,
            "path": path,
            "shared": true,
        }),
    )
    .await?;
    assert!(
        matches!(reply, RpcResult::Err(ref err) if err.code == ErrorCode::Unsupported),
        "旧端发送 workspace_set_file_shared 应返回 Unsupported，实际: {reply:?}"
    );
    Ok(())
}

#[tokio::test]
async fn authorized_files_download_original_bytes_and_scope_boundaries_hold() -> Result<(), String>
{
    let tmp = temp_dir()?;
    let hub_dir = tmp.path().join("hub");
    let mut running = Running::boot(&hub_dir).await?;
    let (first, _events) = running.connect("first").await?;
    let (_, _, peer, _) = running
        .pair_link(&first, "first", "peer", "测试手机")
        .await?;

    let project = tmp.path().join("project");
    std::fs::create_dir(&project).map_err(|err| err.to_string())?;
    for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
        for (dir, allowed) in [
            (tmp.path(), false),
            (hub_dir.as_path(), false),
            (project.as_path(), true),
        ] {
            let selection_error = rpc_expect!(
                pool,
                hub,
                Command::ListDirs {
                    path: Some(dir.display().to_string()),
                    after: None,
                },
                Reply::Dirs { selection_error, .. } => selection_error
            );
            assert_eq!(selection_error.is_none(), allowed);
        }
        assert!(create_session(pool, hub, tmp.path()).await.is_err());
        assert!(create_session(pool, hub, &hub_dir).await.is_err());
    }
    let sid = create_session(&first, "first", &project).await?;
    let other_sid = create_session(&first, "first", &project).await?;
    let archive_dir = tmp.path().join("hub").join("sessions").join(&sid);
    std::fs::create_dir_all(&archive_dir).map_err(|err| err.to_string())?;
    let archive = archive_dir.join("handoff-raw.md");
    std::fs::write(&archive, "受保护内部数据").map_err(|err| err.to_string())?;
    let archive = archive.to_string_lossy();
    for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
        for target_sid in [&sid, &other_sid] {
            pairing::assert_remote_code(
                pool,
                hub,
                preview(target_sid, &archive),
                ErrorCode::FileAccessDenied,
            )
            .await?;
        }
    }
    let size: usize = if std::env::var("MESH_E2E_QUICK_DOWNLOAD").as_deref() == Ok("1") {
        2 * 384 * 1024 + 19
    } else {
        26 * 1024 * 1024 + 19
    };
    let pattern: Vec<u8> = (0..251).collect();
    let mut original = pattern.repeat(size.div_ceil(pattern.len()));
    original.truncate(size);
    std::fs::write(project.join("完整报告.bin"), &original).map_err(|err| err.to_string())?;
    let file = rpc_expect!(
        &peer,
        "peer",
        preview(&sid, "完整报告.bin"),
        Reply::WorkspaceFile(file) => file
    );
    assert!(file.binary && file.data_base64.is_none());
    assert_eq!(file.size, size as u64);

    let mut offset = 0_u64;
    let mut revision = None;
    while offset < file.size {
        let part = rpc_expect!(
            &peer,
            "peer",
            chunk(&sid, &file.path, offset, revision.clone()),
            Reply::FileChunk(part) => part
        );
        assert_eq!(part.offset, offset);
        assert_eq!(part.size, original.len() as u64);
        assert_eq!(part.file_name, "完整报告.bin");
        assert!(part.data_base64.len() <= 512 * 1024);
        if let Some(previous) = revision.as_ref() {
            assert_eq!(previous, &part.revision);
        }
        revision = Some(part.revision);
        let bytes = BASE64.decode(part.data_base64).map_err(|e| e.to_string())?;
        assert!(!bytes.is_empty());
        let end = offset as usize + bytes.len();
        assert_eq!(&original[offset as usize..end], &bytes);
        offset = end as u64;
    }

    assert_eq!(offset, size as u64);

    let report = tmp.path().join("外部报告.json");
    let raw = b"{  \"status\" : \"ok\"  }\r\n";
    std::fs::write(&report, raw).map_err(|err| err.to_string())?;
    let absolute = report.to_string_lossy();
    let parent_rel = "../外部报告.json";
    for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
        for req_path in [absolute.as_ref(), parent_rel] {
            let ext_file = rpc_expect!(
                pool,
                hub,
                preview(&other_sid, req_path),
                Reply::WorkspaceFile(ext_file) => ext_file
            );
            let ext_json = serde_json::to_value(&ext_file).map_err(|err| err.to_string())?;
            assert!(
                ext_json.get("shared_with_write").is_none(),
                "FileContent 不应残留 shared_with_write 字段"
            );
            let part = rpc_expect!(
                pool,
                hub,
                chunk(&other_sid, req_path, 0, None),
                Reply::FileChunk(part) => part
            );
            assert_eq!(
                BASE64.decode(part.data_base64).map_err(|e| e.to_string())?,
                raw
            );
        }
    }
    pairing::assert_unpaired_unauthorized(
        running.ws_url(),
        running.pub_key(),
        [
            preview(&sid, "完整报告.bin"),
            preview(&sid, &absolute),
            chunk(&sid, &absolute, 0, None),
        ],
    )
    .await?;
    assert_legacy_share_rejected(&running, &sid, &absolute).await?;

    std::fs::write(project.join(".env"), "TEST_VALUE=fixture").map_err(|err| err.to_string())?;
    let hub_db = hub_dir.join("mesh.db").to_string_lossy().into_owned();
    for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
        let env_file = rpc_expect!(
            pool,
            hub,
            preview(&sid, ".env"),
            Reply::WorkspaceFile(file) => file
        );
        assert_eq!(env_file.content, "TEST_VALUE=fixture");
        for blocked in [hub_db.as_str(), "../hub/mesh.db"] {
            pairing::assert_remote_code(
                pool,
                hub,
                preview(&sid, blocked),
                ErrorCode::FileAccessDenied,
            )
            .await?;
            pairing::assert_remote_code(
                pool,
                hub,
                chunk(&sid, blocked, 0, None),
                ErrorCode::FileAccessDenied,
            )
            .await?;
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&report, project.join("report-link.json"))
            .map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(hub_dir.join("mesh.db"), project.join("db-link.txt"))
            .map_err(|e| e.to_string())?;
        for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
            let linked = rpc_expect!(
                pool,
                hub,
                preview(&sid, "report-link.json"),
                Reply::WorkspaceFile(linked) => linked
            );
            assert_eq!(linked.content, String::from_utf8_lossy(raw));
            pairing::assert_remote_code(
                pool,
                hub,
                preview(&sid, "db-link.txt"),
                ErrorCode::FileAccessDenied,
            )
            .await?;
        }
    }

    let _ = peer.disconnect("peer").await;
    let _ = first.disconnect("first").await;
    running.shutdown_async().await;
    Ok(())
}
