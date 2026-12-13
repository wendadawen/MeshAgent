//! 通过真实 Hub RPC 验证完整下载、平等 Link 会话归属边界、未配对/撤销拒绝、旧共享指令拒绝与敏感路径保护。

use crate::common::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use mesh_connector::{ConnectorError, HubConnector, HubPool};
use mesh_protocol::{Command, ErrorCode, Event, Reply, RpcResult};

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

async fn assert_denied(pool: &HubPool, hub: &str, command: Command, code: ErrorCode) {
    let response = pool.send_command(hub, command).await;
    assert!(matches!(response, Err(ConnectorError::Remote(ref error)) if error.code == code));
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
    let tmp = TempDir::create()?;
    let hub_dir = tmp.path().join("hub");
    let running = Running::boot(&hub_dir).await?;
    let (first, mut events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "first",
    )
    .await?;
    let (peer_info, peer_token, peer, mut peer_events) = pairing::pair_link(
        &first,
        "first",
        running.ws_url(),
        running.pub_key(),
        "peer",
        "测试手机",
    )
    .await?;

    let project = tmp.path().join("project");
    std::fs::create_dir(&project).map_err(|err| err.to_string())?;
    // 包含或指向 Hub 数据目录的路径可供浏览，但两端一律不能用来创建会话；正常子目录可选。
    for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
        for (dir, allowed) in [
            (tmp.path(), false),
            (hub_dir.as_path(), false),
            (project.as_path(), true),
        ] {
            let cmd = Command::ListDirs {
                path: Some(dir.display().to_string()),
            };
            let Reply::Dirs {
                selection_error, ..
            } = rpc(pool, hub, cmd).await?
            else {
                return Err("未返回目录选择状态".into());
            };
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
    std::fs::write(&archive, "交接历史正文").map_err(|err| err.to_string())?;
    let archive = archive.to_string_lossy();
    // 会话交接归档仅归属本会话，两端平等可读本会话、跨会话一律拒绝。
    for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
        assert!(matches!(
            rpc(pool, hub, preview(&sid, &archive)).await?,
            Reply::WorkspaceFile(_)
        ));
        assert_denied(
            pool,
            hub,
            preview(&other_sid, &archive),
            ErrorCode::FileAccessDenied,
        )
        .await;
    }
    // 快检仍跨两片并验证短尾片；默认及完整验收保留超出预览上限的大文件。
    let size: usize = if std::env::var("MESH_E2E_QUICK_DOWNLOAD").as_deref() == Ok("1") {
        2 * 384 * 1024 + 19
    } else {
        26 * 1024 * 1024 + 19
    };
    let pattern: Vec<u8> = (0..251).collect();
    let mut original = pattern.repeat(size.div_ceil(pattern.len()));
    original.truncate(size);
    std::fs::write(project.join("完整报告.bin"), &original).map_err(|err| err.to_string())?;
    let Reply::WorkspaceFile(file) = rpc(&peer, "peer", preview(&sid, "完整报告.bin")).await?
    else {
        return Err("没有返回文件预览".into());
    };
    assert!(file.binary && file.data_base64.is_none());
    assert_eq!(file.size, size as u64);

    let mut offset = 0_u64;
    let mut revision = None;
    while offset < file.size {
        let Reply::FileChunk(part) = rpc(
            &peer,
            "peer",
            chunk(&sid, &file.path, offset, revision.clone()),
        )
        .await?
        else {
            return Err("没有返回原始分片".into());
        };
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

    // 本会话提及的外部文件：已配对两端均可预览与下载且无共享字段残留，未提及会话一律拒绝，无跨会话授权。
    let report = tmp.path().join("外部报告.json");
    let raw = b"{  \"status\" : \"ok\"  }\r\n";
    std::fs::write(&report, raw).map_err(|err| err.to_string())?;
    let absolute = report.to_string_lossy();
    send_text(
        &first,
        "first",
        &sid,
        &format!("报告地址：`{absolute}`"),
        false,
    )
    .await?;
    wait_for_event(&mut events, EVENT_TIMEOUT, |env| {
        env.session_id.as_deref() == Some(sid.as_str())
            && matches!(env.event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
        let Reply::WorkspaceFile(ext_file) = rpc(pool, hub, preview(&sid, &absolute)).await? else {
            return Err(format!("已配对 Link {hub} 未能预览本会话提及的外部文件"));
        };
        let ext_json = serde_json::to_value(&ext_file).map_err(|err| err.to_string())?;
        assert!(
            ext_json.get("shared_with_write").is_none(),
            "FileContent 不应残留 shared_with_write 字段"
        );
        let Reply::FileChunk(part) = rpc(pool, hub, chunk(&sid, &absolute, 0, None)).await? else {
            return Err("没有返回外部报告分片".into());
        };
        assert_eq!(
            BASE64.decode(part.data_base64).map_err(|e| e.to_string())?,
            raw
        );
        assert_denied(
            pool,
            hub,
            preview(&other_sid, &absolute),
            ErrorCode::FileAccessDenied,
        )
        .await;
        assert_denied(
            pool,
            hub,
            chunk(&other_sid, &absolute, 0, None),
            ErrorCode::FileAccessDenied,
        )
        .await;
    }
    // 未配对连接不得读取任何工作区或外部文件。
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
        for blocked in [".env", hub_db.as_str()] {
            assert_denied(
                pool,
                hub,
                preview(&sid, blocked),
                ErrorCode::FileAccessDenied,
            )
            .await;
            assert_denied(
                pool,
                hub,
                chunk(&sid, blocked, 0, None),
                ErrorCode::FileAccessDenied,
            )
            .await;
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&report, project.join("report-link.json"))
            .map_err(|e| e.to_string())?;
        for (pool, hub) in [(&first, "first"), (&peer, "peer")] {
            assert_denied(
                pool,
                hub,
                preview(&sid, "report-link.json"),
                ErrorCode::InvalidInput,
            )
            .await;
        }
    }

    // 禁止自撤；被另一端撤销后失效连接立刻退出，且不得再用旧凭证重连读文件。
    pairing::revoke_and_verify_kicked(
        &first,
        "first",
        &peer_info.id,
        &peer_token,
        &peer,
        "peer",
        &mut peer_events,
        running.ws_url(),
        running.pub_key(),
    )
    .await?;
    let _ = first.disconnect("first").await;
    Ok(())
}
