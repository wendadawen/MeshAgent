//! 对话内协作协议与网关端到端测试：顶层最新页协作状态、按轮只读受限事件快照、
//! 停止子会话范围隔离与平等 Link 协作控制及未配对/撤销拒绝。

use crate::common::{
    EVENT_TIMEOUT, Running, pairing, rpc, rpc_expect, send_text, temp_dir, wait_for_event,
    wait_text_delta, wait_turn_finished,
};
use mesh_connector::{HubEvent, HubPool};
use mesh_protocol::{
    CollabChild, CollabTurn, CollabTurnStatus, Command, ErrorCode, Event, EventEnvelope,
    PermissionMode, ProviderKind, Reply, Session, SessionStatus, TurnKind,
};
use mesh_server::storage::SqliteStore;
use tokio::sync::broadcast;
use uuid::Uuid;

async fn get_detail(
    pool: &HubPool,
    hub: &str,
    sid: &str,
    limit: Option<u32>,
) -> Result<(Session, Vec<EventEnvelope>, Vec<CollabChild>), String> {
    Ok(rpc_expect!(
        pool,
        hub,
        Command::GetSession {
            session_id: sid.into(),
            limit,
        },
        Reply::SessionDetail { session, events, collab, .. } => (*session, events, collab)
    ))
}

async fn read_events(
    pool: &HubPool,
    hub: &str,
    parent_id: &str,
    child_id: &str,
    turn_id: &str,
    after_seq: Option<u64>,
    limit: Option<u32>,
) -> Result<(Vec<EventEnvelope>, bool), String> {
    Ok(rpc_expect!(
        pool,
        hub,
        turn_events_cmd(parent_id, child_id, turn_id, after_seq, limit),
        Reply::CollabTurnEvents { events, has_more } => (events, has_more)
    ))
}

fn turn_events_cmd(
    p: &str,
    c: &str,
    t: &str,
    after_seq: Option<u64>,
    limit: Option<u32>,
) -> Command {
    Command::GetCollabTurnEvents {
        parent_id: p.into(),
        child_id: c.into(),
        turn_id: t.into(),
        after_seq,
        limit,
    }
}

async fn wait_started(rx: &mut broadcast::Receiver<HubEvent>, sid: &str) -> Result<(), String> {
    wait_for_event(rx, EVENT_TIMEOUT, |e| {
        e.session_id.as_deref() == Some(sid) && matches!(e.event, Event::TurnStarted { .. })
    })
    .await?;
    Ok(())
}

async fn seed_session(
    store: &SqliteStore,
    parent_id: Option<&str>,
    title: &str,
    permission: PermissionMode,
) -> Result<String, String> {
    let id = Uuid::new_v4().to_string();
    let session = Session {
        id: id.clone(),
        title: title.to_owned(),
        provider: ProviderKind::Mock,
        model: "mock-fast".to_owned(),
        effort: None,
        fast: false,
        thinking: false,
        context_tier: None,
        agent_models: Default::default(),
        cwd: None,
        permission,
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
        pending_summary: None,
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
        last_user_message_at: 1_700_000_000,
    };
    let ev = Event::SessionUpdated {
        session: Box::new(session.clone()),
    };
    store
        .save_session_events(&session, vec![ev])
        .await
        .map_err(|e| e.to_string())?;
    Ok(id)
}

async fn seed_collab_turn(
    store: &SqliteStore,
    parent_id: &str,
    child_id: &str,
    round: u32,
    chunks: &[&str],
) -> Result<(String, u64, u64), String> {
    let turn_id = Uuid::new_v4().to_string();
    let start_ev = Event::TurnStarted {
        turn_id: turn_id.clone(),
        kind: TurnKind::Chat,
    };
    let started = store
        .append_event(Some(child_id), start_ev)
        .await
        .map_err(|e| e.to_string())?;
    for chunk in chunks {
        let ev = Event::TextDelta {
            text: (*chunk).to_owned(),
        };
        store
            .append_event(Some(child_id), ev)
            .await
            .map_err(|e| e.to_string())?;
    }
    let fin_ev = Event::TurnFinished {
        turn_id: turn_id.clone(),
        ok: true,
        interrupted: false,
        error: None,
        duration_ms: 10,
        wait_ms: 0,
        model: Some("mock-fast".into()),
        provider: Some(ProviderKind::Mock),
        usage: None,
        suppress_notify: false,
        git_base_sha: None,
        git_head_sha: None,
    };
    let finished = store
        .append_event(Some(child_id), fin_ev)
        .await
        .map_err(|e| e.to_string())?;
    let turn = CollabTurn {
        turn_id: turn_id.clone(),
        parent_id: parent_id.into(),
        child_id: child_id.into(),
        round,
        status: CollabTurnStatus::Done,
        start_seq: Some(started.seq),
        end_seq: Some(finished.seq),
        error: None,
        handled_at: None,
        created_at: 1_700_000_010,
        finished_at: Some(1_700_000_020),
    };
    store
        .upsert_collab_turn(&turn)
        .await
        .map_err(|e| e.to_string())?;
    Ok((turn_id, started.seq, finished.seq))
}

fn find_collab<'a>(items: &'a [CollabChild], child_id: &str) -> Result<&'a CollabChild, String> {
    items
        .iter()
        .find(|c| c.child_id == child_id)
        .ok_or_else(|| format!("缺少子会话 {child_id}"))
}

#[tokio::test]
async fn collab_detail_turn_events_isolation_and_stop_child() -> Result<(), String> {
    let data = temp_dir()?;
    let (parent_id, other_parent, child_detach, child_stay, turn_detach_id, start_seq, end_seq) = {
        let store = SqliteStore::open(data.path())
            .await
            .map_err(|e| e.to_string())?;
        let parent_id = seed_session(&store, None, "主对话", PermissionMode::Ask).await?;
        let other_parent = seed_session(&store, None, "其他主对话", PermissionMode::Ask).await?;
        let child_detach =
            seed_session(&store, Some(&parent_id), "原分析子", PermissionMode::Ask).await?;
        let child_stay =
            seed_session(&store, Some(&parent_id), "留守子", PermissionMode::Ask).await?;
        let msg = Event::UserMessage {
            text: "主对话历史".into(),
            images: Vec::new(),
        };
        store
            .append_event(Some(&parent_id), msg)
            .await
            .map_err(|e| e.to_string())?;
        let (turn_id, start_seq, end_seq) = seed_collab_turn(
            &store,
            &parent_id,
            &child_detach,
            1,
            &["分段A", "分段B", "分段C"],
        )
        .await?;
        let _ = seed_collab_turn(&store, &parent_id, &child_stay, 1, &["留守输出"]).await?;
        store.close().await;
        (
            parent_id,
            other_parent,
            child_detach,
            child_stay,
            turn_id,
            start_seq,
            end_seq,
        )
    };

    let mut running = Running::boot(data.path()).await?;
    let hub = "e2e-collab-admin";
    let (pool, mut events) = running.connect(hub).await?;

    // 1. 顶层最新页返回 collab；向前翻页与子会话详情不带 collab。
    let (_, parent_evs, collab) = get_detail(&pool, hub, &parent_id, Some(50)).await?;
    assert_eq!(collab.len(), 2);
    let c_det = find_collab(&collab, &child_detach)?;
    assert!(c_det.turns[0].turn_id == turn_detach_id && c_det.turns[0].handled_at.is_none());
    assert_eq!(
        (c_det.title.as_str(), c_det.model.as_str()),
        ("原分析子", "mock-fast")
    );
    let before = parent_evs.last().ok_or("父会话缺少首页事件")?.seq;
    let older = rpc(
        &pool,
        hub,
        Command::GetSessionHistory {
            session_id: parent_id.clone(),
            before_seq: before,
            limit: Some(10),
        },
    )
    .await?;
    assert!(
        matches!(older, Reply::SessionHistoryPage { events, .. } if !events.is_empty() && events.iter().all(|e| e.seq < before)),
        "向前翻页应非空且只携带游标前的历史事件"
    );
    let (_, _, child_view) = get_detail(&pool, hub, &child_detach, Some(20)).await?;
    assert!(child_view.is_empty(), "子会话不应携带 collab");

    // 2. GetCollabTurnEvents 支持只读分页、拒绝跨父/任意来源，且绝不消费 handled_at。
    let (mut collected, mut cursor, mut saw_more) = (Vec::new(), None, false);
    for _ in 0..8 {
        let (page, has_more) = read_events(
            &pool,
            hub,
            &parent_id,
            &child_detach,
            &turn_detach_id,
            cursor,
            Some(2),
        )
        .await?;
        assert!(page.len() <= 2);
        saw_more |= has_more;
        cursor = page.last().map(|e| e.seq);
        collected.extend(page);
        if !has_more {
            break;
        }
    }
    assert!(
        saw_more
            && collected.len() == 5
            && collected
                .iter()
                .all(|e| e.seq >= start_seq && e.seq <= end_seq)
            && collected.windows(2).all(|w| w[0].seq < w[1].seq),
        "协作分页应完整、严格递增且落在 [start_seq={start_seq}, end_seq={end_seq}] 区间内"
    );
    for (p, c, code) in [
        (&other_parent, &child_detach, ErrorCode::NotFound),
        (&child_detach, &child_detach, ErrorCode::InvalidInput),
        (&parent_id, &other_parent, ErrorCode::NotFound),
    ] {
        let cmd = turn_events_cmd(p, c, &turn_detach_id, None, Some(50));
        pairing::assert_remote_code(&pool, hub, cmd, code).await?;
    }
    let (_, _, after_read) = get_detail(&pool, hub, &parent_id, Some(10)).await?;
    assert_eq!(
        find_collab(&after_read, &child_detach)?.turns[0].handled_at,
        None
    );

    // 3. 停止子会话：父空闲但直属子忙时可打断直属子，且不影响无关独立会话。
    send_text(&pool, hub, &other_parent, "[slow] 持续任务", false).await?;
    wait_text_delta(&mut events, &other_parent, "", EVENT_TIMEOUT).await?;
    send_text(&pool, hub, &child_stay, "[slow] 持续任务", false).await?;
    wait_started(&mut events, &child_stay).await?;
    assert_eq!(
        rpc(
            &pool,
            hub,
            Command::InterruptSession {
                turn_id: None,
                session_id: child_stay.clone()
            }
        )
        .await?,
        Reply::Ok
    );
    let (_, interrupted) = wait_turn_finished(&mut events, &child_stay, EVENT_TIMEOUT).await?;
    assert!(interrupted);
    let (other_live, _, _) = get_detail(&pool, hub, &other_parent, Some(5)).await?;
    assert_eq!(
        other_live.status,
        SessionStatus::Running,
        "停止子会话不得误停无关独立会话"
    );
    pairing::assert_remote_code(
        &pool,
        hub,
        Command::InterruptSession {
            turn_id: None,
            session_id: child_stay,
        },
        ErrorCode::SessionIdle,
    )
    .await?;

    let _ = rpc(
        &pool,
        hub,
        Command::InterruptSession {
            turn_id: crate::common::observed_turn(&pool, hub, &other_parent).await?,
            session_id: other_parent,
        },
    )
    .await?;
    let _ = pool.disconnect(hub).await;
    running.shutdown_async().await;
    Ok(())
}

#[tokio::test]
async fn paired_links_share_collab_controls_while_unpaired_and_revoked_are_denied()
-> Result<(), String> {
    let data = temp_dir()?;
    let (auto_p, ask_of_auto, ask_p, ask_of_ask, turn_id) = {
        let store = SqliteStore::open(data.path())
            .await
            .map_err(|e| e.to_string())?;
        let auto_p = seed_session(&store, None, "自动父", PermissionMode::Auto).await?;
        let ask_of_auto =
            seed_session(&store, Some(&auto_p), "自动父Ask子", PermissionMode::Ask).await?;
        let _ = seed_collab_turn(&store, &auto_p, &ask_of_auto, 1, &["首轮完成"]).await?;
        let ask_p = seed_session(&store, None, "审批父", PermissionMode::Ask).await?;
        let _ = seed_session(&store, Some(&ask_p), "审批父Auto子", PermissionMode::Auto).await?;
        let ask_of_ask =
            seed_session(&store, Some(&ask_p), "审批父Ask子", PermissionMode::Ask).await?;
        let (turn_id, _, _) =
            seed_collab_turn(&store, &ask_p, &ask_of_ask, 1, &["只读快照"]).await?;
        store.close().await;
        (auto_p, ask_of_auto, ask_p, ask_of_ask, turn_id)
    };

    let mut running = Running::boot(data.path()).await?;
    let (first_hub, peer_hub) = ("e2e-collab-first", "e2e-collab-peer");
    let (first_pool, mut first_events) = running.connect(first_hub).await?;

    // 1. 未配对连接一律拒绝协作读取与停止子会话指令。
    pairing::assert_unpaired_unauthorized(
        running.ws_url(),
        running.pub_key(),
        [
            turn_events_cmd(&ask_p, &ask_of_ask, &turn_id, None, Some(50)),
            Command::InterruptSession {
                turn_id: None,
                session_id: auto_p.clone(),
            },
        ],
    )
    .await?;

    // 2. 第二台真实配对端平等拥有协作读/停止子会话能力，同时仍严格遵守父子会话归属。
    let (peer_info, peer_token, peer_pool, mut peer_events) = running
        .pair_link(&first_pool, first_hub, peer_hub, "协作测试端")
        .await?;
    let (snap, _) = read_events(
        &peer_pool,
        peer_hub,
        &ask_p,
        &ask_of_ask,
        &turn_id,
        None,
        Some(50),
    )
    .await?;
    assert!(!snap.is_empty());
    pairing::assert_remote_code(
        &peer_pool,
        peer_hub,
        turn_events_cmd(&auto_p, &ask_of_ask, &turn_id, None, Some(50)),
        ErrorCode::NotFound,
    )
    .await?;

    send_text(
        &peer_pool,
        peer_hub,
        &ask_of_auto,
        "[slow] 协作子运行中",
        false,
    )
    .await?;
    wait_started(&mut first_events, &ask_of_auto).await?;
    send_text(&peer_pool, peer_hub, &auto_p, "[slow] 自动父运行中", false).await?;
    wait_text_delta(&mut first_events, &auto_p, "", EVENT_TIMEOUT).await?;
    let mut child_events = first_pool.subscribe();
    assert_eq!(
        rpc(
            &peer_pool,
            peer_hub,
            Command::InterruptSession {
                turn_id: crate::common::observed_turn(&peer_pool, peer_hub, &ask_of_auto).await?,
                session_id: ask_of_auto.clone()
            }
        )
        .await?,
        Reply::Ok
    );
    assert_eq!(
        rpc(
            &peer_pool,
            peer_hub,
            Command::InterruptSession {
                turn_id: crate::common::observed_turn(&peer_pool, peer_hub, &auto_p).await?,
                session_id: auto_p.clone()
            }
        )
        .await?,
        Reply::Ok
    );
    assert!(
        wait_turn_finished(&mut first_events, &auto_p, EVENT_TIMEOUT)
            .await?
            .1
    );
    assert!(
        wait_turn_finished(&mut child_events, &ask_of_auto, EVENT_TIMEOUT)
            .await?
            .1
    );

    // 3. 真正撤销协作测试端：在线连接被 Unauthorized 踢下线，旧凭证重连与携带 since_seq 补齐均被拒绝。
    pairing::revoke_and_verify_kicked(
        pairing::RevokeCheck {
            revoker: &first_pool,
            revoker_hub: first_hub,
            target_id: &peer_info.id,
            target_token: &peer_token,
            target_pool: &peer_pool,
            target_hub: peer_hub,
            ws_url: running.ws_url(),
            pub_key: running.pub_key(),
        },
        &mut peer_events,
    )
    .await?;
    let rejected_frames =
        pairing::raw_hello_since_seq(running.ws_url(), running.pub_key(), Some(&peer_token), 0)
            .await?;
    assert!(
        rejected_frames.len() == 1
            && matches!(
                rejected_frames.first(),
                Some(mesh_protocol::ServerFrame::Rejected { error })
                    if error.code == ErrorCode::Unauthorized
            ),
        "已撤销协作端重连补齐应被 Unauthorized 拒绝: {rejected_frames:?}"
    );
    let _ = first_pool.disconnect(first_hub).await;
    running.shutdown_async().await;
    Ok(())
}
