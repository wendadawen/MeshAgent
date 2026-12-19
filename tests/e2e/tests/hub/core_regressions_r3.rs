//! 第 3 轮回归 E2E：父子会话取消归档恢复 `bg_tasks`、并发同图附件回滚与孤儿保护、超长幂等键显式拒绝。

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mesh_connector::ConnectorError;
use mesh_protocol::{
    Command, ErrorCode, Event, ImageAttachment, ModelSelection, PermissionMode, ProviderKind,
    Reply, Session, SessionStatus,
};
use mesh_server::storage::{SqliteStore, Store};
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
        created_at: 100,
        updated_at: 100,
    }
}

#[tokio::test]
async fn unarchive_parent_reopens_bg_tasks_for_parent_and_child() -> Result<(), String> {
    let data = TempDir::create()?;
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
                },
            )
            .await
            .map_err(|e| e.to_string())?;
    }

    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-r3-bg",
    )
    .await?;

    // 先归档父会话（级联归档子会话），直接核验真实运行中 Hub 的 bg_tasks 闸门已封禁父子会话。
    let Reply::Session(archived) = rpc(
        &pool,
        "e2e-r3-bg",
        Command::ArchiveSession {
            session_id: parent_id.into(),
            archived: true,
        },
    )
    .await?
    else {
        return Err("ArchiveSession(true) 返回类型不符".into());
    };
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
    let Reply::Session(restored) = rpc(
        &pool,
        "e2e-r3-bg",
        Command::ArchiveSession {
            session_id: parent_id.into(),
            archived: false,
        },
    )
    .await?
    else {
        return Err("ArchiveSession(false) 返回类型不符".into());
    };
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
        let Reply::BgTasks { tasks } = rpc(
            &pool,
            "e2e-r3-bg",
            Command::BgTaskList {
                session_id: sid.into(),
            },
        )
        .await?
        else {
            return Err("BgTaskList 返回类型不符".into());
        };
        assert_eq!(
            tasks.len(),
            1,
            "解档后 {sid} 应可经真实 Hub 查询到新建后台任务"
        );
    }

    // 顺手校验超长幂等键在网关层显式返回 InvalidInput。
    let err = pool
        .send_command(
            "e2e-r3-bg",
            Command::CreateSession {
                provider: ProviderKind::Mock,
                selection: ModelSelection::default(),
                cwd: None,
                title: Some("oversized-idem".into()),
                permission: None,
                idempotency_key: Some("x".repeat(129)),
            },
        )
        .await;
    assert!(
        matches!(err, Err(ConnectorError::Remote(ref p)) if p.code == ErrorCode::InvalidInput),
        "超长幂等键必须显式返回 InvalidInput，实际: {err:?}"
    );

    let _ = pool.disconnect("e2e-r3-bg").await;
    running.shutdown();
    Ok(())
}

#[tokio::test]
async fn concurrent_same_image_writes_preserve_blob_across_prune() -> Result<(), String> {
    let dir = TempDir::create()?;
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
