//! 对话内协作协议与网关端到端测试：顶层最新页协作状态、按轮只读受限事件快照、
//! 单独继续防泄露、停止全部范围隔离与读写 Link 按真实状态鉴权。

use crate::common::{EVENT_TIMEOUT, Running, TempDir, connect, wait_for_event};
use mesh_connector::{ConnectorError, HubConnector, HubEvent, HubPool};
use mesh_protocol::{
    CollabChild, CollabTurn, CollabTurnStatus, Command, ErrorCode, Event, EventEnvelope, LinkLevel,
    PermissionMode, ProviderKind, Reply, Session, SessionStatus, TurnKind,
};
use mesh_server::storage::{SqliteStore, Store};
use tokio::sync::broadcast;
use uuid::Uuid;

async fn rpc(pool: &HubPool, hub: &str, cmd: Command) -> Result<Reply, String> {
    pool.send_command(hub, cmd)
        .await
        .map_err(|e| format!("RPC 失败: {e}"))
}

async fn expect_code(pool: &HubPool, hub: &str, cmd: Command, code: ErrorCode) {
    let res = pool.send_command(hub, cmd).await;
    assert!(
        matches!(res, Err(ConnectorError::Remote(ref p)) if p.code == code),
        "预期 {code:?}，实际 {res:?}"
    );
}

async fn get_detail(
    pool: &HubPool,
    hub: &str,
    sid: &str,
    before_seq: Option<u64>,
    limit: Option<u32>,
) -> Result<(Session, Vec<EventEnvelope>, Vec<CollabChild>), String> {
    let cmd = Command::GetSession {
        session_id: sid.into(),
        before_seq,
        limit,
    };
    match rpc(pool, hub, cmd).await? {
        Reply::SessionDetail {
            session,
            events,
            collab,
            ..
        } => Ok((*session, events, collab)),
        _ => Err("GetSession 未返回 SessionDetail".into()),
    }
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
    let cmd = turn_events_cmd(parent_id, child_id, turn_id, after_seq, limit);
    match rpc(pool, hub, cmd).await? {
        Reply::CollabTurnEvents { events, has_more } => Ok((events, has_more)),
        _ => Err("GetCollabTurnEvents 未返回 CollabTurnEvents".into()),
    }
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

async fn detach_ok(pool: &HubPool, hub: &str, sid: &str) -> Result<Session, String> {
    match rpc(
        pool,
        hub,
        Command::DetachSession {
            session_id: sid.into(),
        },
    )
    .await?
    {
        Reply::Session(s) => Ok(*s),
        _ => Err("DetachSession 未返回 Session".into()),
    }
}

async fn send_msg(pool: &HubPool, hub: &str, sid: &str, text: &str) -> Result<(), String> {
    let cmd = Command::SendMessage {
        session_id: sid.into(),
        text: text.into(),
        images: Vec::new(),
        steer: false,
        idempotency_key: None,
    };
    let _ = rpc(pool, hub, cmd).await?;
    Ok(())
}

async fn wait_delta(rx: &mut broadcast::Receiver<HubEvent>, sid: &str) -> Result<(), String> {
    wait_for_event(rx, EVENT_TIMEOUT, |e| {
        e.session_id.as_deref() == Some(sid) && matches!(e.event, Event::TextDelta { .. })
    })
    .await?;
    Ok(())
}

async fn wait_finished(
    rx: &mut broadcast::Receiver<HubEvent>,
    sid: &str,
    want_interrupted: Option<bool>,
) -> Result<(), String> {
    wait_for_event(rx, EVENT_TIMEOUT, |e| {
        e.session_id.as_deref() == Some(sid)
            && matches!(e.event, Event::TurnFinished { interrupted, .. } if want_interrupted.is_none_or(|w| w == interrupted))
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
    let session: Session = serde_json::from_value(serde_json::json!({
        "id": id,
        "title": title,
        "provider": ProviderKind::Mock,
        "model": "mock-fast",
        "cwd": null,
        "permission": permission,
        "status": SessionStatus::Idle,
        "external_id": null,
        "parent_id": parent_id,
        "archived": false,
        "created_at": 1_700_000_000,
        "updated_at": 1_700_000_000,
    }))
    .map_err(|e| e.to_string())?;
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
) -> Result<(String, u64), String> {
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
        external_id: None,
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
        summary: None,
        error: None,
        handled_at: None,
        created_at: 1_700_000_010,
        finished_at: Some(1_700_000_020),
    };
    store
        .upsert_collab_turn(&turn)
        .await
        .map_err(|e| e.to_string())?;
    Ok((turn_id, finished.seq))
}

async fn pair_write_link(
    admin_pool: &HubPool,
    admin_hub: &str,
    running: &Running,
    write_hub: &str,
) -> Result<(HubPool, broadcast::Receiver<HubEvent>), String> {
    let cmd = Command::CreatePairingCode {
        level: LinkLevel::Write,
    };
    let Reply::PairingCode { code, .. } = rpc(admin_pool, admin_hub, cmd).await? else {
        return Err("生成读写配对码失败".into());
    };
    let (tmp, _) = connect(running.ws_url(), running.pub_key(), None, "pair-tmp").await?;
    let redeem = Command::RedeemPairingCode {
        code,
        link_name: "协作测试端".into(),
    };
    let Reply::Paired { token, .. } = rpc(&tmp, "pair-tmp", redeem).await? else {
        return Err("兑换读写凭证失败".into());
    };
    let _ = tmp.disconnect("pair-tmp").await;
    connect(running.ws_url(), running.pub_key(), Some(&token), write_hub).await
}

fn find_collab<'a>(items: &'a [CollabChild], child_id: &str) -> Result<&'a CollabChild, String> {
    items
        .iter()
        .find(|c| c.child_id == child_id)
        .ok_or_else(|| format!("缺少子会话 {child_id}"))
}

#[tokio::test]
async fn collab_detail_turn_events_detach_isolation_and_stop_all() -> Result<(), String> {
    let data = TempDir::create()?;
    let (parent_id, other_parent, child_detach, child_stay, turn_detach_id, end_seq) = {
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
        let (turn_id, end_seq) = seed_collab_turn(
            &store,
            &parent_id,
            &child_detach,
            1,
            &["分段A", "分段B", "分段C"],
        )
        .await?;
        let _ = seed_collab_turn(&store, &parent_id, &child_stay, 1, &["留守输出"]).await?;
        (
            parent_id,
            other_parent,
            child_detach,
            child_stay,
            turn_id,
            end_seq,
        )
    };

    let running = Running::boot(data.path()).await?;
    let hub = "e2e-collab-admin";
    let (pool, mut events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        hub,
    )
    .await?;

    // 1. 顶层最新页返回 collab；向前翻页与子会话详情不带 collab。
    let (_, parent_evs, collab) = get_detail(&pool, hub, &parent_id, None, Some(50)).await?;
    assert_eq!(collab.len(), 2);
    let c_det = find_collab(&collab, &child_detach)?;
    assert!(
        !c_det.detached
            && c_det.turns[0].turn_id == turn_detach_id
            && c_det.turns[0].handled_at.is_none()
    );
    assert_eq!(
        (c_det.title.as_str(), c_det.model.as_str()),
        ("原分析子", "mock-fast")
    );
    let (_, _, older) = get_detail(
        &pool,
        hub,
        &parent_id,
        parent_evs.last().map(|e| e.seq),
        Some(10),
    )
    .await?;
    assert!(older.is_empty(), "向前翻页不应携带 collab");
    let (_, _, child_view) = get_detail(&pool, hub, &child_detach, None, Some(20)).await?;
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
    assert!(saw_more && collected.len() == 5 && collected.iter().all(|e| e.seq <= end_seq));
    for (p, c, code) in [
        (&other_parent, &child_detach, ErrorCode::NotFound),
        (&child_detach, &child_detach, ErrorCode::InvalidInput),
        (&parent_id, &other_parent, ErrorCode::NotFound),
    ] {
        let cmd = turn_events_cmd(p, c, &turn_detach_id, None, Some(50));
        expect_code(&pool, hub, cmd, code).await;
    }
    let (_, _, after_read) = get_detail(&pool, hub, &parent_id, None, Some(10)).await?;
    assert_eq!(
        find_collab(&after_read, &child_detach)?.turns[0].handled_at,
        None
    );

    // 3. 单独继续后，原父不得泄露新标题、新模型、归档状态或私聊正文。
    assert_eq!(detach_ok(&pool, hub, &child_detach).await?.parent_id, None);
    expect_code(
        &pool,
        hub,
        Command::DetachSession {
            session_id: child_detach.clone(),
        },
        ErrorCode::InvalidInput,
    )
    .await;
    let _ = rpc(
        &pool,
        hub,
        Command::RenameSession {
            session_id: child_detach.clone(),
            title: "私密独立标题".into(),
        },
    )
    .await?;
    let _ = rpc(
        &pool,
        hub,
        Command::SetSessionModel {
            session_id: child_detach.clone(),
            model: "mock-pro".into(),
            effort: None,
            fast: None,
            thinking: None,
            context_tier: None,
        },
    )
    .await?;
    send_msg(&pool, hub, &child_detach, "SECRET_PRIVATE_AFTER_DETACH").await?;
    wait_finished(&mut events, &child_detach, None).await?;
    let _ = rpc(
        &pool,
        hub,
        Command::ArchiveSession {
            session_id: child_detach.clone(),
            archived: true,
        },
    )
    .await?;

    let (_, _, post_collab) = get_detail(&pool, hub, &parent_id, None, Some(10)).await?;
    let snap = find_collab(&post_collab, &child_detach)?;
    assert!(snap.detached && !snap.archived);
    assert_eq!(
        (snap.title.as_str(), snap.model.as_str()),
        ("原分析子", "mock-fast")
    );
    let (post_evs, has_more) = read_events(
        &pool,
        hub,
        &parent_id,
        &child_detach,
        &turn_detach_id,
        None,
        Some(200),
    )
    .await?;
    assert!(!has_more && post_evs.iter().all(|e| e.seq <= end_seq));
    assert!(!post_evs.iter().any(|e| matches!(
        &e.event,
        Event::UserMessage { text, .. } | Event::TextDelta { text } if text.contains("SECRET_PRIVATE_AFTER_DETACH")
    )));

    // 4. 停止全部：父空闲但直属子忙时可打断直属子，且不影响已脱离独立会话。
    let _ = rpc(
        &pool,
        hub,
        Command::ArchiveSession {
            session_id: child_detach.clone(),
            archived: false,
        },
    )
    .await?;
    for sid in [&child_detach, &child_stay] {
        send_msg(&pool, hub, sid, "[slow] 持续任务").await?;
        wait_delta(&mut events, sid).await?;
    }
    assert_eq!(
        rpc(
            &pool,
            hub,
            Command::InterruptSessionAll {
                session_id: parent_id.clone()
            }
        )
        .await?,
        Reply::Ok
    );
    wait_finished(&mut events, &child_stay, Some(true)).await?;
    let (det_live, _, _) = get_detail(&pool, hub, &child_detach, None, Some(5)).await?;
    assert_eq!(
        det_live.status,
        SessionStatus::Running,
        "旧父停止全部不得误停已脱离会话"
    );
    expect_code(
        &pool,
        hub,
        Command::InterruptSessionAll {
            session_id: parent_id,
        },
        ErrorCode::SessionIdle,
    )
    .await;

    let _ = rpc(
        &pool,
        hub,
        Command::InterruptSession {
            session_id: child_detach,
        },
    )
    .await?;
    let _ = pool.disconnect(hub).await;
    drop(running);
    Ok(())
}

#[tokio::test]
async fn write_link_collab_auth_follows_real_state() -> Result<(), String> {
    let data = TempDir::create()?;
    let (auto_p, ask_of_auto, ask_p, auto_of_ask, ask_of_ask, turn_id) = {
        let store = SqliteStore::open(data.path())
            .await
            .map_err(|e| e.to_string())?;
        let auto_p = seed_session(&store, None, "自动父", PermissionMode::Auto).await?;
        let ask_of_auto =
            seed_session(&store, Some(&auto_p), "自动父Ask子", PermissionMode::Ask).await?;
        let ask_p = seed_session(&store, None, "审批父", PermissionMode::Ask).await?;
        let auto_of_ask =
            seed_session(&store, Some(&ask_p), "审批父Auto子", PermissionMode::Auto).await?;
        let ask_of_ask =
            seed_session(&store, Some(&ask_p), "审批父Ask子", PermissionMode::Ask).await?;
        let (turn_id, _) = seed_collab_turn(&store, &ask_p, &ask_of_ask, 1, &["只读快照"]).await?;
        (auto_p, ask_of_auto, ask_p, auto_of_ask, ask_of_ask, turn_id)
    };

    let running = Running::boot(data.path()).await?;
    let (admin_hub, write_hub) = ("e2e-collab-auth-admin", "e2e-collab-auth-write");
    let (admin_pool, mut admin_events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        admin_hub,
    )
    .await?;
    let (write_pool, _write_events) =
        pair_write_link(&admin_pool, admin_hub, &running, write_hub).await?;

    // 1. 含 Auto 权限的父子家族均禁止读写 Link 单独继续或停止全部。
    for cmd in [
        Command::DetachSession {
            session_id: ask_of_auto,
        },
        Command::DetachSession {
            session_id: auto_of_ask.clone(),
        },
        Command::InterruptSessionAll { session_id: auto_p },
        Command::InterruptSessionAll {
            session_id: ask_p.clone(),
        },
    ] {
        expect_code(&write_pool, write_hub, cmd, ErrorCode::Forbidden).await;
    }

    // 2. 读写 Link 可只读查看协作轮次事件，并可单独继续纯 Ask 父子。
    let (snap, _) = read_events(
        &write_pool,
        write_hub,
        &ask_p,
        &ask_of_ask,
        &turn_id,
        None,
        Some(50),
    )
    .await?;
    assert!(!snap.is_empty());
    assert_eq!(
        detach_ok(&write_pool, write_hub, &ask_of_ask)
            .await?
            .parent_id,
        None
    );

    // 3. 管理员将 Auto 子会话脱离后，Ask 父不再挂有 Auto 子会话，读写 Link 可按真实状态停止全部。
    let _ = detach_ok(&admin_pool, admin_hub, &auto_of_ask).await?;
    send_msg(&write_pool, write_hub, &ask_p, "[slow] 审批父运行中").await?;
    wait_delta(&mut admin_events, &ask_p).await?;
    assert_eq!(
        rpc(
            &write_pool,
            write_hub,
            Command::InterruptSessionAll {
                session_id: ask_p.clone()
            }
        )
        .await?,
        Reply::Ok
    );
    wait_finished(&mut admin_events, &ask_p, Some(true)).await?;

    let _ = write_pool.disconnect(write_hub).await;
    let _ = admin_pool.disconnect(admin_hub).await;
    drop(running);
    Ok(())
}
