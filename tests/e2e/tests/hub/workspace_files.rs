//! 通过真实 Hub RPC 验证完整下载、平等 Link 会话归属边界、未配对/撤销拒绝、旧共享指令拒绝与敏感路径保护。

use crate::common::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use mesh_protocol::{Command, ErrorCode, Reply, RpcResult};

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
    // 包含或指向 Hub 数据目录的路径可供浏览，但两端一律不能用来创建会话；正常子目录可选。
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
    // 移除交接归档特权洞口后，Hub 内部会话目录一律受保护，任何会话与 Link 均不可读取。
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

    // 已配对两端均可直接只读预览与下载项目外普通文件（绝对路径、`../` 相对路径及项目内外部软链），无需先被 Agent 原文提及。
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
        // 用户项目内 .env 可正常只读预览，仅 Hub 内部数据库与运行态受保护。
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
