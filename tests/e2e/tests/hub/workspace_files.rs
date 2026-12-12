//! 通过真实 Hub RPC 验证完整下载与两档 Link 的文件授权。

use crate::common::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use mesh_connector::{ConnectorError, HubConnector, HubPool};
use mesh_protocol::{Command, ErrorCode, Event, LinkLevel, Reply};

fn preview(session: &str, path: &str) -> Command {
    Command::WorkspaceReadFile {
        session_id: session.into(),
        path: path.into(),
    }
}

fn share(session: &str, path: &str, shared: bool) -> Command {
    Command::WorkspaceSetFileShared {
        session_id: session.into(),
        path: path.into(),
        shared,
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

#[tokio::test]
async fn authorized_files_download_original_bytes_and_sharing_is_revocable() -> Result<(), String> {
    let tmp = TempDir::create()?;
    let running = Running::boot(&tmp.path().join("hub")).await?;
    let (admin, mut events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "admin",
    )
    .await?;
    let Reply::PairingCode { code, .. } = rpc(
        &admin,
        "admin",
        Command::CreatePairingCode {
            level: LinkLevel::Write,
        },
    )
    .await?
    else {
        return Err("没有返回读写配对码".into());
    };
    let (pair, _) = connect(running.ws_url(), running.pub_key(), None, "pair").await?;
    let Reply::Paired { token, .. } = rpc(
        &pair,
        "pair",
        Command::RedeemPairingCode {
            code,
            link_name: "测试手机".into(),
        },
    )
    .await?
    else {
        return Err("没有返回读写凭证".into());
    };
    let (writer, _) = connect(running.ws_url(), running.pub_key(), Some(&token), "writer").await?;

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

    // 外部文件需要管理员授权；同名邻居与其它会话保持独立。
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
        share(&sid, &absolute, true),
        ErrorCode::Forbidden,
    )
    .await;
    assert!(matches!(
        rpc(&admin, "admin", share(&sid, &absolute, true)).await?,
        Reply::Ok
    ));
    assert!(matches!(
        rpc(&writer, "writer", preview(&sid, &absolute)).await?,
        Reply::WorkspaceFile(_)
    ));
    assert_denied(
        &writer,
        "writer",
        preview(&other_sid, &absolute),
        ErrorCode::FileAccessDenied,
    )
    .await;
    let Reply::FileChunk(part) = rpc(&writer, "writer", chunk(&sid, &absolute, 0, None)).await?
    else {
        return Err("没有返回外部报告分片".into());
    };
    assert_eq!(
        BASE64.decode(part.data_base64).map_err(|e| e.to_string())?,
        raw
    );
    assert!(matches!(
        rpc(&admin, "admin", share(&sid, &absolute, false)).await?,
        Reply::Ok
    ));
    assert_denied(
        &writer,
        "writer",
        chunk(&sid, &absolute, 0, None),
        ErrorCode::FileAccessDenied,
    )
    .await;

    std::fs::write(project.join(".env"), "TEST_VALUE=fixture").map_err(|err| err.to_string())?;
    for (pool, hub) in [(&admin, "admin"), (&writer, "writer")] {
        assert_denied(
            pool,
            hub,
            preview(&sid, ".env"),
            ErrorCode::FileAccessDenied,
        )
        .await;
        assert_denied(
            pool,
            hub,
            chunk(&sid, ".env", 0, None),
            ErrorCode::FileAccessDenied,
        )
        .await;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&report, project.join("report-link.json"))
            .map_err(|e| e.to_string())?;
        assert_denied(
            &writer,
            "writer",
            preview(&sid, "report-link.json"),
            ErrorCode::InvalidInput,
        )
        .await;
    }
    Ok(())
}
