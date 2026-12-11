//! 第 1 阶段端到端测试：管理员停机、后台重启无感续聊与断线重连补齐。

mod common;

use std::path::Path;

use common::*;
use mesh_connector::{HubConnector, HubEvent, HubPool};
use mesh_protocol::{Command, Reply};
use tokio::sync::broadcast;
use tokio::time::timeout;

async fn finish_turn1(
    pool: &HubPool,
    events: &mut broadcast::Receiver<HubEvent>,
    cwd: &Path,
) -> Result<(String, String, u64), String> {
    let session_id = create_session(pool, "e2e-admin", cwd).await?;
    let (queued, _) = send_text(pool, "e2e-admin", &session_id, "你好 MeshAgent", false).await?;
    if queued {
        return Err("第 1 轮不应排队".into());
    }
    collect_own_turn(events, &session_id, "你好 MeshAgent", EVENT_TIMEOUT).await?;
    let session = session_from(
        rpc(
            pool,
            "e2e-admin",
            Command::GetSession {
                session_id: session_id.clone(),
                before_seq: None,
                limit: None,
            },
        )
        .await?,
    )?;
    let external_id = match session.external_id {
        Some(id) if !id.is_empty() => id,
        _ => return Err("第 1 轮后缺少 external_id".into()),
    };
    let history = expect_events(
        rpc(
            pool,
            "e2e-admin",
            Command::EventsSince {
                since_seq: 0,
                limit: None,
            },
        )
        .await?,
    )?;
    ensure_strict_seq(&history.events, 0)?;
    if history.events.last().map(|env| env.seq) != Some(history.latest_seq) {
        return Err("第 1 轮事件页未覆盖最新序号".into());
    }
    if !joined_text(&history.events).contains("[model=mock-fast]") {
        return Err("持久化历史缺少首轮模型标记".into());
    }
    Ok((session_id, external_id, history.latest_seq))
}

async fn verify_turn2(
    running: &Running,
    session_id: &str,
    external_id: &str,
    seq_after_turn1: u64,
) -> Result<(), String> {
    let (pool, mut events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-resume",
    )
    .await?;
    let session = session_from(
        rpc(
            &pool,
            "e2e-resume",
            Command::GetSession {
                session_id: session_id.to_owned(),
                before_seq: None,
                limit: None,
            },
        )
        .await?,
    )?;
    if session.id != session_id || session.external_id.as_deref() != Some(external_id) {
        return Err(format!("重启后会话未保留: {session:?}"));
    }
    let restored = expect_events(
        rpc(
            &pool,
            "e2e-resume",
            Command::EventsSince {
                since_seq: 0,
                limit: None,
            },
        )
        .await?,
    )?;
    if restored.latest_seq != seq_after_turn1
        || !joined_text(&restored.events).contains("[model=mock-fast]")
    {
        return Err(format!("重启后历史丢失，latest={}", restored.latest_seq));
    }
    ensure_strict_seq(&restored.events, 0)?;

    let (queued, _) = send_text(&pool, "e2e-resume", session_id, "第二轮", false).await?;
    if queued {
        return Err("第 2 轮不应排队".into());
    }
    let live = collect_own_turn(&mut events, session_id, "第二轮", EVENT_TIMEOUT).await?;
    let marker = format!("[ext={external_id}]");
    if !joined_text(&live).contains(&marker) {
        return Err(format!("第 2 轮输出缺少 {marker}: {}", joined_text(&live)));
    }
    ensure_finished_ok(&live, session_id)?;
    let session = session_from(
        rpc(
            &pool,
            "e2e-resume",
            Command::GetSession {
                session_id: session_id.to_owned(),
                before_seq: None,
                limit: None,
            },
        )
        .await?,
    )?;
    if session.external_id.as_deref() != Some(external_id) {
        return Err("第 2 轮后 external_id 发生变化".into());
    }
    pool.disconnect("e2e-resume")
        .await
        .map_err(|err| format!("断开续聊连接失败: {err}"))?;

    let (catchup, _events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-catchup",
    )
    .await?;
    let incremental = expect_events(
        rpc(
            &catchup,
            "e2e-catchup",
            Command::EventsSince {
                since_seq: seq_after_turn1,
                limit: None,
            },
        )
        .await?,
    )?;
    ensure_strict_seq(&incremental.events, seq_after_turn1)?;
    if incremental.events.last().map(|env| env.seq) != Some(incremental.latest_seq) {
        return Err("增量事件页未覆盖最新序号".into());
    }
    if !joined_text(&incremental.events).contains(&marker) {
        return Err(format!("补齐事件缺少 {marker}"));
    }
    ensure_live_covered(&live, &incremental.events, seq_after_turn1)?;
    catchup
        .disconnect("e2e-catchup")
        .await
        .map_err(|err| format!("断开补齐连接失败: {err}"))?;
    Ok(())
}

#[tokio::test]
async fn admin_link_can_stop_hub() -> Result<(), String> {
    let temp = TempDir::create()?;
    let mut running = Running::boot(temp.path()).await?;
    let (pool, _events) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-stop",
    )
    .await?;
    let reply = rpc(&pool, "e2e-stop", Command::StopHub).await?;
    let stopped = timeout(EVENT_TIMEOUT, running.stop_requested()).await;
    running.shutdown();
    match (reply, stopped) {
        (Reply::Ok, Ok(())) => Ok(()),
        (Reply::Ok, Err(_)) => Err("Hub 未收到停止请求".into()),
        (other, _) => Err(format!("停止 Hub 返回了意外结果: {other:?}")),
    }
}

#[tokio::test]
async fn restart_resume_and_reconnect_catchup() -> Result<(), String> {
    let temp = TempDir::create()?;
    let work = TempDir::create()?;
    let mut running = Running::boot(temp.path()).await?;
    let turn1 = {
        let (pool, mut events) = connect(
            running.ws_url(),
            running.pub_key(),
            Some(running.token()),
            "e2e-admin",
        )
        .await?;
        let result = finish_turn1(&pool, &mut events, work.path()).await;
        let disconnected = pool
            .disconnect("e2e-admin")
            .await
            .map_err(|err| format!("断开第 1 轮连接失败: {err}"));
        match (result, disconnected) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(err), _) => Err(err),
            (Ok(_), Err(err)) => Err(err),
        }
    }?;
    let (session_id, external_id, seq_after_turn1) = turn1;
    running.shutdown();
    tokio::task::yield_now().await;
    let token = running.token().to_owned();
    running = Running::restart(temp.path(), token).await?;
    let result = verify_turn2(&running, &session_id, &external_id, seq_after_turn1).await;
    running.shutdown();
    result
}

#[tokio::test]
async fn listener_conflict_does_not_recover_another_hubs_active_sessions() -> Result<(), String> {
    use mesh_protocol::SessionStatus;
    use mesh_server::storage::{SqliteStore, Store};

    let data = TempDir::create()?;
    let work = TempDir::create()?;
    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = connect(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        "e2e-bind",
    )
    .await?;
    let id = create_session(&pool, "e2e-bind", work.path()).await?;
    let store = SqliteStore::open(data.path())
        .await
        .map_err(|err| err.to_string())?;
    let mut session = store
        .get_session(&id)
        .await
        .map_err(|err| err.to_string())?
        .ok_or("缺少会话")?;
    session.status = SessionStatus::Running;
    store
        .save_session(&session)
        .await
        .map_err(|err| err.to_string())?;
    let before = store.latest_seq().await.map_err(|err| err.to_string())?;
    let bind = running
        .ws_url()
        .strip_prefix("ws://")
        .ok_or("本地监听地址格式无效")?
        .trim_end_matches('/');
    let mut config = server_config(data.path());
    config.bind_addr = bind.to_owned();
    assert!(matches!(
        mesh_server::start_server(config).await,
        Err(mesh_server::ServerError::Transport(_))
    ));
    assert_eq!(
        store.latest_seq().await.map_err(|err| err.to_string())?,
        before
    );
    assert_eq!(
        store
            .get_session(&id)
            .await
            .map_err(|err| err.to_string())?
            .map(|s| s.status),
        Some(SessionStatus::Running)
    );
    running.shutdown();
    Ok(())
}
