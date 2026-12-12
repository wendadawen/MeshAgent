//! 通过真实 Hub RPC 验证完整下载、旧读写 Link 外部文件边界、旧共享指令拒绝与敏感路径保护。

use crate::common::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use mesh_connector::{ConnectorError, HubConnector, HubPool};
use mesh_protocol::{
    ClientFrame, Command, ErrorCode, Event, PROTOCOL_VERSION, Reply, RpcResult, ServerFrame,
};
use mesh_transport::{Endpoint, MeshTransport, Transport};
use tokio::time::timeout;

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
    let ch = MeshTransport::client()
        .connect(&Endpoint::LanWs {
            url: running.ws_url().to_owned(),
            expected_pub_key: Some(running.pub_key().to_owned()),
        })
        .await
        .map_err(|err| format!("直连旧端验证通道失败: {err}"))?;
    let hello = serde_json::to_vec(&ClientFrame::Hello {
        protocol_version: PROTOCOL_VERSION,
        token: Some(running.token().to_owned()),
        since_seq: None,
    })
    .map_err(|err| err.to_string())?;
    ch.send(hello).await.map_err(|err| err.to_string())?;
    let welcome_raw = timeout(CONNECT_TIMEOUT, ch.recv())
        .await
        .map_err(|_| "等待握手响应超时".to_owned())?
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "握手前连接已关闭".to_owned())?;
    let welcome: ServerFrame =
        serde_json::from_slice(&welcome_raw).map_err(|err| err.to_string())?;
    assert!(matches!(welcome, ServerFrame::Welcome { .. }));

    let legacy_req = serde_json::to_vec(&serde_json::json!({
        "frame": "request",
        "id": 99,
        "command": {
            "type": "workspace_set_file_shared",
            "session_id": session_id,
            "path": path,
            "shared": true,
        }
    }))
    .map_err(|err| err.to_string())?;
    ch.send(legacy_req).await.map_err(|err| err.to_string())?;
    let reply = timeout(CONNECT_TIMEOUT, async {
        loop {
            let Some(bytes) = ch.recv().await.map_err(|err| err.to_string())? else {
                return Err("等待旧指令拒绝响应前通道关闭".to_owned());
            };
            let frame: ServerFrame =
                serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
            if let ServerFrame::Response { id: 99, result } = frame {
                return Ok(result);
            }
        }
    })
    .await
    .map_err(|_| "等待旧共享指令响应超时".to_owned())??;
    assert!(
        matches!(reply, RpcResult::Err(ref err) if err.code == ErrorCode::Unsupported),
        "旧端发送 workspace_set_file_shared 应返回 Unsupported，实际: {reply:?}"
    );
    let _ = ch.close().await;
    Ok(())
}

#[tokio::test]
async fn authorized_files_download_original_bytes_and_legacy_write_stays_scoped()
-> Result<(), String> {
    let tmp = TempDir::create()?;
    let hub_dir = tmp.path().join("hub");
    let running = Running::boot(&hub_dir).await?;
    let (admin, mut events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "admin",
    )
    .await?;
    let (_, _, writer, _) = legacy_link::connect_legacy_write_link(
        &hub_dir,
        running.ws_url(),
        running.pub_key(),
        "writer",
        "测试手机",
    )
    .await?;

    let project = tmp.path().join("project");
    std::fs::create_dir(&project).map_err(|err| err.to_string())?;
    // 包含 Hub 数据目录的上级目录可供浏览，不能用来创建会话；正常子目录可选。
    for (pool, hub) in [(&admin, "admin"), (&writer, "writer")] {
        for (dir, allowed) in [(tmp.path(), false), (project.as_path(), true)] {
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
    }
    let Reply::Dirs {
        selection_error, ..
    } = rpc(&writer, "writer", Command::ListDirs { path: None }).await?
    else {
        return Err("未返回主目录选择状态".into());
    };
    assert!(
        selection_error.is_some(),
        "普通 Link 不能选中包含敏感目录的主目录"
    );
    let sid = create_session(&admin, "admin", &project).await?;
    let other_sid = create_session(&admin, "admin", &project).await?;
    let archive_dir = tmp.path().join("hub").join("sessions").join(&sid);
    std::fs::create_dir_all(&archive_dir).map_err(|err| err.to_string())?;
    let archive = archive_dir.join("handoff-raw.md");
    std::fs::write(&archive, "交接历史正文").map_err(|err| err.to_string())?;
    let archive = archive.to_string_lossy();
    assert!(matches!(
        rpc(&writer, "writer", preview(&sid, &archive)).await?,
        Reply::WorkspaceFile(_)
    ));
    assert_denied(
        &writer,
        "writer",
        preview(&other_sid, &archive),
        ErrorCode::FileAccessDenied,
    )
    .await;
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
    let Reply::WorkspaceFile(file) = rpc(&writer, "writer", preview(&sid, "完整报告.bin")).await?
    else {
        return Err("没有返回文件预览".into());
    };
    assert!(file.binary && file.data_base64.is_none());
    assert_eq!(file.size, size as u64);

    let mut offset = 0_u64;
    let mut revision = None;
    while offset < file.size {
        let Reply::FileChunk(part) = rpc(
            &writer,
            "writer",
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

    // 本会话提及的外部文件：平等 Link 可只读预览与下载且无共享字段残留，未提及会话与旧读写 Link 均拒绝。
    let report = tmp.path().join("外部报告.json");
    let raw = b"{  \"status\" : \"ok\"  }\r\n";
    std::fs::write(&report, raw).map_err(|err| err.to_string())?;
    let absolute = report.to_string_lossy();
    send_text(
        &admin,
        "admin",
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
    let Reply::WorkspaceFile(ext_file) = rpc(&admin, "admin", preview(&sid, &absolute)).await?
    else {
        return Err("平等 Link 未能预览本会话提及的外部文件".into());
    };
    let ext_json = serde_json::to_value(&ext_file).map_err(|err| err.to_string())?;
    assert!(
        ext_json.get("shared_with_write").is_none(),
        "FileContent 不应残留 shared_with_write 字段"
    );
    let Reply::FileChunk(part) = rpc(&admin, "admin", chunk(&sid, &absolute, 0, None)).await?
    else {
        return Err("没有返回外部报告分片".into());
    };
    assert_eq!(
        BASE64.decode(part.data_base64).map_err(|e| e.to_string())?,
        raw
    );
    assert_denied(
        &admin,
        "admin",
        preview(&other_sid, &absolute),
        ErrorCode::FileAccessDenied,
    )
    .await;
    assert_denied(
        &writer,
        "writer",
        preview(&sid, &absolute),
        ErrorCode::FileAccessDenied,
    )
    .await;
    assert_denied(
        &writer,
        "writer",
        chunk(&sid, &absolute, 0, None),
        ErrorCode::FileAccessDenied,
    )
    .await;
    assert_denied(
        &writer,
        "writer",
        preview(&other_sid, &absolute),
        ErrorCode::FileAccessDenied,
    )
    .await;
    assert_legacy_share_rejected(&running, &sid, &absolute).await?;

    std::fs::write(project.join(".env"), "TEST_VALUE=fixture").map_err(|err| err.to_string())?;
    let hub_db = hub_dir.join("mesh.db").to_string_lossy().into_owned();
    for (pool, hub) in [(&admin, "admin"), (&writer, "writer")] {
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
        for (pool, hub) in [(&admin, "admin"), (&writer, "writer")] {
            assert_denied(
                pool,
                hub,
                preview(&sid, "report-link.json"),
                ErrorCode::InvalidInput,
            )
            .await;
        }
    }
    Ok(())
}
