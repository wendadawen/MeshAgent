//! 核心回归 E2E：显式 `StreamResync` 闭环、Worktree 归档回收与脏目录保护、WebControl 与受控文件上传安全校验。

use std::path::Path;
use std::process::Command as StdCommand;
use std::time::Duration;

use crate::common::*;
use mesh_connector::ConnectorError;
use mesh_protocol::{
    ClientFrame, Command, ErrorCode, ModelSelection, PROTOCOL_VERSION, ProviderKind, Reply,
    ServerFrame, WebCdpNavAction, WebControlHolder,
};
use mesh_transport::{Channel, Dialer, Endpoint, MeshDialer};
use tokio::time::timeout;

fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = StdCommand::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    let output = cmd
        .args(["-c", "core.fsmonitor=false", "-c", "core.quotepath=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|err| format!("执行 git {} 失败: {err}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {} 失败: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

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
    let data = TempDir::create()?;
    let work = TempDir::create()?;
    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-resync",
    )
    .await?;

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
    running.shutdown();
    Ok(())
}

#[tokio::test]
async fn worktree_bind_and_archive_cleanup_removes_clean_and_protects_dirty() -> Result<(), String>
{
    let tmp = TempDir::create()?;
    let data = tmp.path().join("hub");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).map_err(|e| e.to_string())?;
    run_git(&repo, &["init", "-b", "main"])?;
    run_git(&repo, &["config", "user.email", "e2e@example.com"])?;
    run_git(&repo, &["config", "user.name", "E2E"])?;
    std::fs::write(repo.join("README.md"), "hello\n").map_err(|e| e.to_string())?;
    run_git(&repo, &["add", "README.md"])?;
    run_git(&repo, &["commit", "-m", "init"])?;

    let mut running = Running::boot(&data).await?;
    let (pool, _) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-wt",
    )
    .await?;

    let make_session = |title: &str| Command::CreateSession {
        provider: ProviderKind::Mock,
        selection: ModelSelection {
            model: Some("mock-fast".into()),
            ..Default::default()
        },
        cwd: Some(repo.to_string_lossy().into_owned()),
        title: Some(title.into()),
        permission: None,
        idempotency_key: None,
    };
    let Reply::Session(s_clean) = rpc(&pool, "e2e-wt", make_session("干净会话")).await? else {
        return Err("创建 s_clean 失败".into());
    };
    let Reply::Session(s_dirty) = rpc(&pool, "e2e-wt", make_session("脏会话")).await? else {
        return Err("创建 s_dirty 失败".into());
    };

    let Reply::WorkspaceWorktreeCreated(wt_clean) = rpc(
        &pool,
        "e2e-wt",
        Command::WorkspaceWorktreeCreate {
            session_id: s_clean.id.clone(),
            branch_name: Some("wt-clean".into()),
            base_ref: None,
            bind_session: true,
        },
    )
    .await?
    else {
        return Err("创建 wt_clean 失败".into());
    };
    let Reply::WorkspaceWorktreeCreated(wt_dirty) = rpc(
        &pool,
        "e2e-wt",
        Command::WorkspaceWorktreeCreate {
            session_id: s_dirty.id.clone(),
            branch_name: Some("wt-dirty".into()),
            base_ref: None,
            bind_session: true,
        },
    )
    .await?
    else {
        return Err("创建 wt_dirty 失败".into());
    };

    assert!(Path::new(&wt_clean.path).is_dir());
    assert!(Path::new(&wt_dirty.path).is_dir());
    // 脏目录写入未提交修改，归档时必须安全跳过保护用户改动。
    std::fs::write(Path::new(&wt_dirty.path).join("uncommitted.txt"), "wip")
        .map_err(|e| e.to_string())?;

    let _ = rpc(
        &pool,
        "e2e-wt",
        Command::ArchiveSession {
            session_id: s_clean.id.clone(),
            archived: true,
        },
    )
    .await?;
    assert!(
        !Path::new(&wt_clean.path).exists(),
        "归档干净的受管 Worktree 会话后应自动安全回收目录"
    );

    let _ = rpc(
        &pool,
        "e2e-wt",
        Command::ArchiveSession {
            session_id: s_dirty.id.clone(),
            archived: true,
        },
    )
    .await?;
    assert!(
        Path::new(&wt_dirty.path).is_dir(),
        "归档含未提交改动的 Worktree 时必须安全跳过，绝不丢失数据"
    );

    let _ = pool.disconnect("e2e-wt").await;
    running.shutdown();
    Ok(())
}

#[tokio::test]
async fn web_control_and_owned_cdp_enforce_ownership_and_block_sensitive_upload()
-> Result<(), String> {
    let data = TempDir::create()?;
    let work = TempDir::create()?;
    std::fs::write(work.path().join(".env"), "SECRET=1").map_err(|e| e.to_string())?;
    std::fs::write(work.path().join("safe.txt"), "ok").map_err(|e| e.to_string())?;

    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-web",
    )
    .await?;
    let session_id = create_session(&pool, "e2e-web", work.path()).await?;

    // 1. WebControlGet / WebControlSet 正常切换 AI <-> Human 控制权。
    let Reply::WebControl(initial) = rpc(
        &pool,
        "e2e-web",
        Command::WebControlGet {
            session_id: session_id.clone(),
        },
    )
    .await?
    else {
        return Err("WebControlGet 返回类型不符".into());
    };
    assert_eq!(initial.holder, WebControlHolder::Ai);

    let Reply::WebControl(taken) = rpc(
        &pool,
        "e2e-web",
        Command::WebControlSet {
            session_id: session_id.clone(),
            holder: WebControlHolder::Human,
        },
    )
    .await?
    else {
        return Err("WebControlSet 返回类型不符".into());
    };
    assert_eq!(taken.holder, WebControlHolder::Human);

    // 2. 未附着标签的 CDP 控制指令全部走 cdp_*_owned 并显式拒绝。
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

    // 3. WebCdpSetFileInput 先校验活跃会话与附着归属，再校验工作区与敏感路径（拒绝 .env 与软链逃逸）。
    let outside = TempDir::create()?;
    std::fs::write(outside.path().join("outside-secret.txt"), "top-secret")
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        outside.path().join("outside-secret.txt"),
        work.path().join("escape.txt"),
    )
    .map_err(|e| e.to_string())?;

    for bad_path in [".env", "escape.txt", "missing-file.txt"] {
        let err = pool
            .send_command(
                "e2e-web",
                Command::WebCdpSetFileInput {
                    tab_id: "unattached-tab".into(),
                    session_id: session_id.clone(),
                    backend_node_id: 1,
                    paths: vec![bad_path.into()],
                },
            )
            .await
            .expect_err("未附着标签必须被归属预检统一拦截");
        assert!(
            matches!(err, ConnectorError::Remote(ref p) if p.code == ErrorCode::InvalidInput),
            "期望未附着标签统一报 InvalidInput，实际: {err}"
        );
    }

    // 直接验证异步上传路径策略：放行工作区内普通文件，严拒软链逃逸与敏感凭据。
    assert!(
        mesh_server::workspace::web_dialog::validate_file_input_paths_async(
            work.path().to_path_buf(),
            data.path().to_path_buf(),
            vec!["safe.txt".into()],
        )
        .await
        .is_ok()
    );
    for forbidden in [".env", "escape.txt"] {
        #[cfg(not(unix))]
        if forbidden == "escape.txt" {
            continue;
        }
        assert!(
            mesh_server::workspace::web_dialog::validate_file_input_paths_async(
                work.path().to_path_buf(),
                data.path().to_path_buf(),
                vec![forbidden.into()],
            )
            .await
            .is_err(),
            "上传校验必须拦截 {forbidden}"
        );
    }

    // 4. 另起一活跃会话 B：在会话 A 持有人机锁期间，会话 B 禁止关闭共享浏览器。
    let other_session = create_session(&pool, "e2e-web", work.path()).await?;
    let err = pool
        .send_command(
            "e2e-web",
            Command::WebBrowserClose {
                session_id: other_session.clone(),
            },
        )
        .await
        .expect_err("存在人工接管锁时禁止跨会话关闭共享浏览器");
    assert!(
        matches!(err, ConnectorError::Remote(ref p) if p.code == ErrorCode::InvalidInput),
        "期望拒绝跨会话关浏览器，实际: {err}"
    );

    // 5. 归档会话后，WebControlSet / WebBrowserClose / WebCdpCloseTab 均须返回 SessionArchived。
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
        Command::WebControlSet {
            session_id: session_id.clone(),
            holder: WebControlHolder::Human,
        },
        Command::WebBrowserClose {
            session_id: session_id.clone(),
        },
        Command::WebCdpCloseTab {
            port: 9222,
            target_id: "t-1".into(),
            session_id: session_id.clone(),
        },
    ] {
        let err = pool
            .send_command("e2e-web", archived_cmd)
            .await
            .expect_err("已归档会话不得操作网页控制权或浏览器");
        assert!(
            matches!(err, ConnectorError::Remote(ref p) if p.code == ErrorCode::SessionArchived),
            "期望 SessionArchived，实际: {err}"
        );
    }

    let _ = pool.disconnect("e2e-web").await;
    running.shutdown();
    Ok(())
}

#[tokio::test]
async fn parent_child_web_control_shares_root_lock_and_proxy_blocks_cross_session()
-> Result<(), String> {
    use mesh_protocol::{PermissionMode, Session, SessionStatus};
    use mesh_server::storage::{SqliteStore, Store};
    use mesh_server::workspace::{WebCdpProxy, WebPreviewManager};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    let data = TempDir::create()?;
    let parent_id = "sess-parent-web";
    let child_id = "sess-child-web";
    {
        let store = SqliteStore::open(data.path())
            .await
            .map_err(|e| e.to_string())?;
        for (id, parent) in [(parent_id, None), (child_id, Some(parent_id))] {
            store
                .save_session(&Session {
                    id: id.into(),
                    title: id.into(),
                    provider: ProviderKind::Mock,
                    model: "mock-fast".into(),
                    effort: None,
                    fast: false,
                    thinking: false,
                    context_tier: None,
                    agent_models: Default::default(),
                    cwd: None,
                    permission: PermissionMode::Auto,
                    status: SessionStatus::Idle,
                    external_id: None,
                    parent_id: parent.map(str::to_owned),
                    archived: false,
                    unread: false,
                    pinned_at: None,
                    context_used: None,
                    context_limit: 0,
                    auto_compact_threshold: None,
                    process_alive: false,
                    created_at: 100,
                    updated_at: 100,
                })
                .await
                .map_err(|e| e.to_string())?;
        }
    }

    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-web-pc",
    )
    .await?;

    // 1. 子会话置人机锁必须归一化到根父会话，父会话查询同步看到 Human 且 session_id 指向根会话。
    let Reply::WebControl(child_set) = rpc(
        &pool,
        "e2e-web-pc",
        Command::WebControlSet {
            session_id: child_id.into(),
            holder: WebControlHolder::Human,
        },
    )
    .await?
    else {
        return Err("子会话 WebControlSet 返回类型不符".into());
    };
    assert_eq!(child_set.session_id, parent_id);
    assert_eq!(child_set.holder, WebControlHolder::Human);

    let Reply::WebControl(parent_get) = rpc(
        &pool,
        "e2e-web-pc",
        Command::WebControlGet {
            session_id: parent_id.into(),
        },
    )
    .await?
    else {
        return Err("父会话 WebControlGet 返回类型不符".into());
    };
    assert_eq!(parent_get.session_id, parent_id);
    assert_eq!(parent_get.holder, WebControlHolder::Human);

    // 2. WebCdpProxy 跨会话 WS 握手拒绝、非法 target_id 拒绝、令牌吊销与无明文 argv 令牌文件。
    let (tx, _) = tokio::sync::broadcast::channel(8);
    let mgr = WebPreviewManager::new(data.path().to_path_buf(), tx);
    let proxy = WebCdpProxy::start(mgr.clone())
        .await
        .map_err(|e| e.to_string())?;
    let ep_a = proxy.endpoint_for_owner(parent_id);
    let ep_b = proxy.endpoint_for_owner("sess-other");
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
    proxy.revoke_owner(parent_id);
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
        .mcp_for_owner("sess-other", data.path())
        .ok_or("mcp_for_owner 返回 None")?;
    assert!(mcp.args.iter().all(|a| !a.contains(tok_b)));
    assert!(
        mcp.env
            .iter()
            .any(|(k, v)| k == "MESH_BROWSER_CDP_TOKEN_FILE" && Path::new(v).is_file())
    );

    proxy.cleanup_all_tokens();
    proxy.shutdown_handle().notify_waiters();
    mgr.shutdown_all().await;
    let _ = pool.disconnect("e2e-web-pc").await;
    running.shutdown();
    Ok(())
}
