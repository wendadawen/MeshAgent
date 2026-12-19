//! 驱动重复结束与协作重放是两个不同的入口；分别验证历史与主会话唤醒。

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use mesh_protocol::{CollabTurnStatus, Event, PermissionMode, ProviderKind, TurnKind};
use mesh_providers::{MockDriver, ProviderRegistry};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

use super::question_lifecycle::{ScriptedDriver, err};
use super::{TeamCoordinator, create_parent, spawn_mock_child, wait_session_ev};
use crate::sessions::SessionManager;
use crate::storage::{SqliteStore, Store};
use crate::team::events::on_turn_finished;

type ManualHarness = (
    Arc<SqliteStore>,
    Arc<SessionManager>,
    Arc<TeamCoordinator>,
    Arc<Notify>,
    PathBuf,
    PathBuf,
);

async fn make_manual_harness() -> Result<ManualHarness, String> {
    let base = std::env::temp_dir().join(format!("mesh-team-replay-{}", Uuid::new_v4()));
    let (data_dir, work_dir) = (base.join("data"), base.join("work"));
    tokio::fs::create_dir_all(&data_dir).await.map_err(err)?;
    tokio::fs::create_dir_all(&work_dir).await.map_err(err)?;

    let store = Arc::new(SqliteStore::open_in_memory().await.map_err(err)?);
    let release = Arc::new(Notify::new());
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(ScriptedDriver {
        inner: MockDriver::new(),
        release: Arc::clone(&release),
    }));
    let sessions = Arc::new(SessionManager::new(
        Arc::clone(&store) as Arc<dyn Store>,
        Arc::new(providers),
        data_dir.clone(),
    ));
    let encoded = serde_json::to_string(&BTreeMap::from([(
        ProviderKind::Mock,
        vec!["mock-fast".to_owned()],
    )]))
    .map_err(err)?;
    store
        .set_meta("delegated_models", &encoded)
        .await
        .map_err(err)?;
    let coord = Arc::new(TeamCoordinator {
        sessions: Arc::clone(&sessions),
        data_dir,
        rpc_addr: "127.0.0.1:0".parse().map_err(err)?,
        tokens: std::sync::Mutex::new(crate::team::TeamTokens::default()),
        delegation_enabled: Arc::new(AtomicBool::new(true)),
        delegation_refresh: Mutex::new(true),
        lag_recovery_running: AtomicBool::new(false),
        lag_recovery_pending: AtomicBool::new(false),
        escalation_timeout: Duration::from_secs(30),
        notified_questions: Mutex::new(HashSet::new()),
        inflight_spawns: std::sync::Mutex::new(std::collections::HashMap::new()),
        dedup: crate::team::dedup::SpawnDedup::default(),
        on_child_archived: std::sync::Mutex::new(None),
        shutdown: Arc::new(Notify::new()),
    });
    sessions
        .set_extra_mcp_provider(coord.extra_mcp_provider())
        .await;
    sessions
        .set_auto_approve_tool(coord.auto_approve_tool_checker())
        .await;
    Ok((store, sessions, coord, release, work_dir, base))
}

#[tokio::test]
async fn duplicate_and_late_completions_only_publish_and_wake_once()
-> Result<(), Box<dyn std::error::Error>> {
    // 这里不启动自动消费，手动将同一完成回调交给协作，能明确等待所有重放都处理完毕。
    let (store, sessions, coord, release, work, base) = make_manual_harness().await?;
    let parent = create_parent(&sessions, &work, "主会话", PermissionMode::Auto)
        .await?
        .id;
    let mut rx = sessions.subscribe();
    let (child, first) = spawn_mock_child(&coord, &parent, "协作", "[double_finish]").await?;
    wait_session_ev(&mut rx, &child, |e| {
        matches!(e, Event::ContextUpdated { used: 123, .. })
    })
    .await?;
    let child_events = store
        .list_session_events_range(&child, None, None, 100)
        .await?;
    let finishes: Vec<_> = child_events
        .iter()
        .filter_map(|e| match &e.event {
            Event::TurnFinished { turn_id, .. } => Some(turn_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(finishes, [first.as_str()], "不能编造第二个轮次");

    let complete = async |tid: &str| on_turn_finished(&coord, &child, tid, true).await;
    tokio::join!(complete(&first), complete(&first));
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    complete(&first).await;

    // 父会话忙时，第二轮已完成但未消费，第三轮在运行中被归档。
    let (queued, _) = sessions
        .send_message(&parent, "[ask_question]", vec![], false)
        .await?;
    assert!(!queued);
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(e, Event::QuestionRequested { .. })
    })
    .await?;
    let second = Uuid::new_v4();
    sessions
        .dispatch_collab_turn(&parent, &child, second, "第二轮")
        .await?;
    wait_session_ev(&mut rx,&child,|e| matches!(e, Event::TurnFinished {turn_id, ok:true,..} if *turn_id == second.to_string())).await?;
    complete(&second.to_string()).await;
    assert_eq!(
        sessions
            .list_collab_turns(&parent, Some(&child), true)
            .await?
            .len(),
        1
    );
    let third = Uuid::new_v4();
    sessions
        .dispatch_collab_turn(&parent, &child, third, "[late_finish_after_stop]")
        .await?;
    wait_session_ev(
        &mut rx,
        &child,
        |e| matches!(e, Event::TextDelta {text} if text.contains("before-archive-body")),
    )
    .await?;
    assert!(sessions.archive_session(&parent, true).await?.archived);
    release.notify_one();
    for archived in [true, false] {
        if !archived {
            assert!(!sessions.archive_session(&parent, false).await?.archived);
        }
        for id in [&first, &second.to_string(), &third.to_string()] {
            complete(id).await;
        }
        assert!(
            sessions
                .list_collab_turns(&parent, Some(&child), true)
                .await?
                .is_empty()
        );
    }

    let fourth = Uuid::new_v4();
    sessions
        .dispatch_collab_turn(&parent, &child, fourth, "恢复后的新轮次")
        .await?;
    wait_session_ev(
        &mut rx,
        &child,
        |e| matches!(e, Event::TurnFinished {turn_id,ok:true,..} if *turn_id == fourth.to_string()),
    )
    .await?;
    complete(&fourth.to_string()).await;
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(
            e,
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            }
        )
    })
    .await?;
    wait_session_ev(&mut rx, &parent, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let mut wakes = Vec::new();
    let mut users = Vec::new();
    for event in store
        .list_session_events_range(&parent, None, None, 200)
        .await?
    {
        match event.event {
            Event::UserMessage { text, .. } => users.push(text),
            Event::TurnStarted {
                kind: TurnKind::System,
                ..
            } => wakes.push(String::new()),
            Event::TextDelta { text } if let Some(wake) = wakes.last_mut() => wake.push_str(&text),
            _ => {}
        }
    }
    assert_eq!(users, ["[ask_question]"]);
    assert_eq!(wakes.len(), 2);
    assert!(wakes[0].contains(&first) && wakes[1].contains(&fourth.to_string()));
    let turns = sessions
        .list_collab_turns(&parent, Some(&child), false)
        .await?;
    assert_eq!(turns.len(), 4);
    for (index, turn) in turns.iter().enumerate() {
        assert_eq!(turn.round as usize, index + 1);
        assert!(turn.handled_at.is_some());
        assert_eq!(
            turn.status,
            if index == 2 {
                CollabTurnStatus::Interrupted
            } else {
                CollabTurnStatus::Done
            }
        );
        if index < 3 {
            assert!(!wakes[1].contains(&turn.turn_id));
        }
    }
    let child_events = store
        .list_session_events_range(&child, None, None, 200)
        .await?;
    assert!(!child_events.iter().any(|e| matches!(&e.event, Event::TurnFinished {turn_id,ok:true,..} if turn_id == &third.to_string() || turn_id == "turn")));
    coord.shutdown();
    sessions.shutdown_all().await;
    std::fs::remove_dir_all(base)?;
    Ok(())
}

#[tokio::test]
async fn recover_after_lag_revokes_archived_parent_tokens_and_coalesces_concurrent_calls()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::team::events::recover_after_lag;

    let (_store, sessions, coord, _release, work, base) = make_manual_harness().await?;
    let active_parent = create_parent(&sessions, &work, "活跃父", PermissionMode::Auto).await?;
    let archived_parent = create_parent(&sessions, &work, "归档父", PermissionMode::Auto).await?;

    // 仅为两父会话签发磁盘令牌文件（不启动事件循环，模拟滞后期间漏收归档事件）。
    let active_mcps = coord.mcp_for_session(&active_parent);
    let archived_mcps = coord.mcp_for_session(&archived_parent);
    let token_path = |mcps: &[mesh_protocol::ExternalMcpServer]| -> Option<PathBuf> {
        mcps.first().and_then(|s| {
            s.args
                .windows(2)
                .find(|w| w[0] == "--token-file")
                .map(|w| PathBuf::from(&w[1]))
        })
    };
    let active_file = token_path(&active_mcps).ok_or("活跃父未签发令牌文件")?;
    let archived_file = token_path(&archived_mcps).ok_or("归档父未签发令牌文件")?;
    assert!(active_file.is_file() && archived_file.is_file());

    // 归档其中一个父会话（无事件循环消费 SessionUpdated，模拟事件滞后丢失）。
    assert!(
        sessions
            .archive_session(&archived_parent.id, true)
            .await?
            .archived
    );
    assert!(archived_file.is_file(), "滞后前残留令牌文件仍在磁盘");

    // 并发触发多次 recover_after_lag：单飞合并执行，且差集吊销已归档父会话令牌、保留活跃父令牌。
    tokio::join!(
        recover_after_lag(&coord),
        recover_after_lag(&coord),
        recover_after_lag(&coord)
    );
    assert!(
        !archived_file.exists(),
        "滞后恢复应删除已归档父会话的磁盘令牌"
    );
    assert!(active_file.is_file(), "活跃父会话令牌必须保留");
    assert_eq!(coord.issued_token_parents(), vec![active_parent.id.clone()]);

    coord.shutdown();
    sessions.shutdown_all().await;
    std::fs::remove_dir_all(base)?;
    Ok(())
}

#[tokio::test]
async fn spawn_dispatch_failure_archives_child_and_broadcasts_archived_event()
-> Result<(), Box<dyn std::error::Error>> {
    let (_store, sessions, coord, _release, work, base) = make_manual_harness().await?;
    let parent = create_parent(&sessions, &work, "父会话", PermissionMode::Auto).await?;
    let mut rx = sessions.subscribe();
    // 置位停机屏障令首轮 dispatch_collab_turn 失败，触发 tools.rs 的 archive_owned_child 回收。
    sessions.shutdown_all().await;
    let res = coord
        .call_tool(
            &parent.id,
            "mesh_team_spawn_child",
            &serde_json::json!({
                "provider": "mock",
                "model": "mock-fast",
                "task": "必然派发失败",
            }),
        )
        .await;
    assert!(res.is_err());

    // 上层/订阅方应收到该孤儿子会话 archived=true 的 SessionUpdated 广播。
    let archived_child = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let env = rx.recv().await.map_err(err)?;
            if let Event::SessionUpdated { session } = env.event
                && session.parent_id.as_deref() == Some(parent.id.as_str())
                && session.archived
            {
                return Ok::<_, String>(session.id);
            }
        }
    })
    .await??;
    assert!(sessions.get_session(&archived_child).await?.archived);

    coord.shutdown();
    sessions.shutdown_all().await;
    std::fs::remove_dir_all(base)?;
    Ok(())
}
