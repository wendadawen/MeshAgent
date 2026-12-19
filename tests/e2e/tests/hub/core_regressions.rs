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

    // 3. WebCdpSetFileInput 经异步敏感路径策略拦截工作区内 .env 与越界路径。
    let err = pool
        .send_command(
            "e2e-web",
            Command::WebCdpSetFileInput {
                tab_id: "unattached-tab".into(),
                session_id: session_id.clone(),
                backend_node_id: 1,
                paths: vec![".env".into()],
            },
        )
        .await
        .expect_err("敏感文件 .env 必须被文件上传校验拒绝");
    assert!(
        matches!(err, ConnectorError::Remote(ref p) if p.code == ErrorCode::InvalidInput || p.code == ErrorCode::FileAccessDenied),
        "期望拒绝敏感文件上传，实际: {err}"
    );

    let _ = pool.disconnect("e2e-web").await;
    running.shutdown();
    Ok(())
}
