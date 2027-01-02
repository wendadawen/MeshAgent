//! 第 3 轮回归 E2E：父子会话取消归档恢复 `bg_tasks`、并发同图附件回滚与孤儿保护、超长幂等键显式拒绝。

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_protocol::{
    Command, ErrorCode, Event, ImageAttachment, ModelSelection, PermissionMode, ProviderKind,
    Reply, Session, SessionStatus,
};
use mesh_server::storage::SqliteStore;
use tokio::time::timeout;

use crate::common::*;

fn sample_session(id: &str, parent_id: Option<&str>) -> Session {
    Session {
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
        parent_id: parent_id.map(str::to_owned),
        archived: false,
        unread: false,
        pinned_at: None,
        context_used: None,
        context_limit: 0,
        auto_compact_threshold: None,
        process_alive: false,
        active_bg_tasks: 0,
        running_commands: 0,
        pending_summary: None,
        created_at: 100,
        updated_at: 100,
        last_user_message_at: 100,
    }
}

#[tokio::test]
async fn unarchive_parent_reopens_bg_tasks_for_parent_and_child() -> Result<(), String> {
    let data = temp_dir()?;
    let parent_id = "sess-bg-parent";
    let child_id = "sess-bg-child";
    {
        let store = SqliteStore::open(data.path())
            .await
            .map_err(|e| e.to_string())?;
        store
            .save_session(&sample_session(parent_id, None))
            .await
            .map_err(|e| e.to_string())?;
        store
            .save_session(&sample_session(child_id, Some(parent_id)))
            .await
            .map_err(|e| e.to_string())?;
        // 写入一条启动事件，确保恢复父会话时该子会话被识别为有历史的非孤儿子会话。
        store
            .append_event(
                Some(child_id),
                Event::UserMessage {
                    text: "child history".into(),
                    images: Vec::new(),
                    send_key: None,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        store.close().await;
    }

    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = running.connect("e2e-r3-bg").await?;

    // 先归档父会话（级联归档子会话），直接核验真实运行中 Hub 的 bg_tasks 闸门已封禁父子会话。
    let archived = rpc_expect!(
        &pool,
        "e2e-r3-bg",
        Command::ArchiveSession {
            session_id: parent_id.into(),
            archived: true,
        },
        Reply::Session(archived) => archived
    );
    assert!(archived.archived);

    let real_bg = running
        ._server
        .handle
        .as_ref()
        .ok_or("缺少运行中 Hub 句柄")?
        .bg_tasks()
        .clone();
    assert!(
        real_bg
            .schedule_timer(parent_id, None, 60, "p-closed".into())
            .await
            .is_err(),
        "归档关闭后真实 Hub 的父会话必须拒绝新建后台任务"
    );
    assert!(
        real_bg
            .schedule_timer(child_id, None, 60, "c-closed".into())
            .await
            .is_err(),
        "归档关闭后真实 Hub 的子会话必须拒绝新建后台任务"
    );

    // 取消归档父会话（级联恢复子会话），端到端核验 router -> reopen_if_active 已重开父子闸门。
    let restored = rpc_expect!(
        &pool,
        "e2e-r3-bg",
        Command::ArchiveSession {
            session_id: parent_id.into(),
            archived: false,
        },
        Reply::Session(restored) => restored
    );
    assert!(!restored.archived);

    assert!(
        real_bg
            .schedule_timer(parent_id, None, 60, "p-reopened".into())
            .await
            .is_ok(),
        "解档后真实 Hub 的父会话必须允许新建后台任务"
    );
    assert!(
        real_bg
            .schedule_timer(child_id, None, 60, "c-reopened".into())
            .await
            .is_ok(),
        "解档后真实 Hub 的子会话必须允许新建后台任务"
    );
    for sid in [parent_id, child_id] {
        let tasks = rpc_expect!(
            &pool,
            "e2e-r3-bg",
            Command::BgTaskList {
                session_id: sid.into(),
            },
            Reply::BgTasks { tasks } => tasks
        );
        assert_eq!(
            tasks.len(),
            1,
            "解档后 {sid} 应可经真实 Hub 查询到新建后台任务"
        );
    }

    // 顺手校验超长幂等键在网关层显式返回 InvalidInput。
    pairing::assert_remote_code(
        &pool,
        "e2e-r3-bg",
        Command::CreateSession {
            provider: ProviderKind::Mock,
            selection: ModelSelection::default(),
            cwd: None,
            title: Some("oversized-idem".into()),
            permission: None,
            idempotency_key: Some("x".repeat(129)),
        },
        ErrorCode::InvalidInput,
    )
    .await?;

    let _ = pool.disconnect("e2e-r3-bg").await;
    running.shutdown_async().await;
    Ok(())
}

/// 独有验证点：在真实 SQLite 连接池与磁盘附件去重路径下，8 个并发 `tokio::spawn` 写入
/// 相同图片并与 `prune_orphan_attachments` 真并发竞态（单测 `attachments_tests.rs` 仅覆
/// 盖内部步骤的确定性顺序交错，未覆盖多线程连接池与落盘去重的真实并发竞争）。
#[tokio::test]
async fn concurrent_same_image_writes_preserve_blob_across_prune() -> Result<(), String> {
    let dir = temp_dir()?;
    let store = std::sync::Arc::new(
        SqliteStore::open(dir.path())
            .await
            .map_err(|e| e.to_string())?,
    );
    let raw = vec![0x89, b'P', b'N', b'G', 7, 7, 7, 8, 8, 8, 9, 9, 9];
    let b64 = STANDARD.encode(&raw);

    let mut handles = Vec::new();
    for i in 0..8usize {
        let s = std::sync::Arc::clone(&store);
        let b64 = b64.clone();
        handles.push(tokio::spawn(async move {
            s.append_event(
                Some(&format!("s-{i}")),
                Event::UserMessage {
                    text: format!("img-{i}"),
                    images: vec![ImageAttachment {
                        name: "shared.png".into(),
                        mime_type: "image/png".into(),
                        data_base64: b64,
                    }],
                    send_key: None,
                },
            )
            .await
            .map_err(|e| e.to_string())
        }));
    }
    let pruner = {
        let s = std::sync::Arc::clone(&store);
        tokio::spawn(async move {
            s.prune_orphan_attachments()
                .await
                .map_err(|e| e.to_string())
        })
    };

    for h in handles {
        timeout(Duration::from_secs(5), h)
            .await
            .map_err(|_| "并发写图超时".to_owned())?
            .map_err(|e| e.to_string())??;
    }
    timeout(Duration::from_secs(5), pruner)
        .await
        .map_err(|_| "并发清理超时".to_owned())?
        .map_err(|e| e.to_string())??;

    assert_eq!(
        store
            .prune_orphan_attachments()
            .await
            .map_err(|e| e.to_string())?,
        0
    );
    for i in 0..8usize {
        let events = store
            .list_session_events_before(&format!("s-{i}"), None, 10)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(events.len(), 1);
        match &events[0].event {
            Event::UserMessage { images, .. } => assert_eq!(images[0].data_base64, b64),
            other => return Err(format!("意外事件: {other:?}")),
        }
    }
    Ok(())
}

fn count_bin_blobs(dir: &std::path::Path) -> usize {
    let mut count = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            count += count_bin_blobs(&p);
        } else if p.extension().and_then(|s| s.to_str()) == Some("bin") {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn failed_multi_image_write_rolls_back_orphan_blob_and_keeps_live_blob() -> Result<(), String>
{
    let dir = temp_dir()?;
    let store = SqliteStore::open(dir.path())
        .await
        .map_err(|e| e.to_string())?;
    let att_dir = dir.path().join("attachments");
    let live_b64 = STANDARD.encode([0x89, b'P', b'N', b'G', 1, 2, 3, 4, 5]);
    let doomed_b64 = STANDARD.encode([0x89, b'P', b'N', b'G', 9, 8, 7, 6, 5]);

    store
        .append_event(
            Some("s-live"),
            Event::UserMessage {
                text: "keep".into(),
                images: vec![ImageAttachment {
                    name: "live.png".into(),
                    mime_type: "image/png".into(),
                    data_base64: live_b64.clone(),
                }],
                send_key: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(count_bin_blobs(&att_dir), 1);

    let err = store
        .append_event(
            Some("s-rollback"),
            Event::UserMessage {
                text: "must-fail".into(),
                images: vec![
                    ImageAttachment {
                        name: "doomed.png".into(),
                        mime_type: "image/png".into(),
                        data_base64: doomed_b64,
                    },
                    ImageAttachment {
                        name: "shared-live.png".into(),
                        mime_type: "image/png".into(),
                        data_base64: live_b64.clone(),
                    },
                    ImageAttachment {
                        name: "bad.png".into(),
                        mime_type: "image/png".into(),
                        data_base64: "!!!not-valid-base64!!!".into(),
                    },
                ],
                send_key: None,
            },
        )
        .await;
    assert!(err.is_err(), "包含非法 Base64 图片的事件必须写入失败");
    assert_eq!(
        count_bin_blobs(&att_dir),
        1,
        "写入失败后应回滚删除新建的 doomed 附件且保留存活 live 附件"
    );
    assert!(
        store
            .list_session_events_before("s-rollback", None, 10)
            .await
            .map_err(|e| e.to_string())?
            .is_empty(),
        "失败事件不得落盘到会话历史"
    );
    assert_eq!(
        store
            .prune_orphan_attachments()
            .await
            .map_err(|e| e.to_string())?,
        0
    );
    let live_events = store
        .list_session_events_before("s-live", None, 10)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(live_events.len(), 1);
    match &live_events[0].event {
        Event::UserMessage { images, .. } => assert_eq!(images[0].data_base64, live_b64),
        other => return Err(format!("意外存活事件: {other:?}")),
    }
    Ok(())
}
