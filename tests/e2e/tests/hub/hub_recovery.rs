//! 第 1 阶段端到端测试：管理员停机、后台重启无感续聊与断线重连补齐。

use std::path::Path;

use crate::common::*;
use mesh_connector::{HubEvent, HubPool};
use mesh_protocol::{Command, Event, EventEnvelope, Reply, ServerFrame};
use tokio::sync::broadcast;
use tokio::time::{Instant, timeout};

struct EventPage {
    events: Vec<EventEnvelope>,
    latest_seq: u64,
}

async fn catchup_since(running: &Running, since_seq: u64) -> Result<EventPage, String> {
    let frames = pairing::raw_hello_since_seq(
        running.ws_url(),
        running.pub_key(),
        Some(running.token()),
        since_seq,
    )
    .await?;
    let latest_seq = match frames.first() {
        Some(ServerFrame::Welcome { latest_seq, .. }) => *latest_seq,
        other => return Err(format!("补齐握手未返回 Welcome: {other:?}")),
    };
    let events = frames
        .into_iter()
        .filter_map(|frame| match frame {
            ServerFrame::Event { envelope } => Some(envelope),
            _ => None,
        })
        .collect();
    Ok(EventPage { events, latest_seq })
}

async fn finish_turn1(
    running: &Running,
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
    let (session, _) = session_events(pool, "e2e-admin", &session_id).await?;
    let external_id = match session.external_id {
        Some(id) if !id.is_empty() => id,
        _ => return Err("第 1 轮后缺少 external_id".into()),
    };
    let history = catchup_since(running, 0).await?;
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
    let (pool, mut events) = running.connect("e2e-resume").await?;
    let (session, _) = session_events(&pool, "e2e-resume", session_id).await?;
    if session.id != session_id || session.external_id.as_deref() != Some(external_id) {
        return Err(format!("重启后会话未保留: {session:?}"));
    }
    let restored = catchup_since(running, 0).await?;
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
    let (session, _) = session_events(&pool, "e2e-resume", session_id).await?;
    if session.external_id.as_deref() != Some(external_id) {
        return Err("第 2 轮后 external_id 发生变化".into());
    }
    pool.disconnect("e2e-resume")
        .await
        .map_err(|err| format!("断开续聊连接失败: {err}"))?;

    // 通过真实 Hello { since_seq } 握手验证增量补齐完整覆盖第 2 轮事件。
    let incremental = catchup_since(running, seq_after_turn1).await?;
    ensure_strict_seq(&incremental.events, seq_after_turn1)?;
    if incremental.events.last().map(|env| env.seq) != Some(incremental.latest_seq) {
        return Err("增量事件页未覆盖最新序号".into());
    }
    if !joined_text(&incremental.events).contains(&marker) {
        return Err(format!("补齐事件缺少 {marker}"));
    }
    ensure_live_covered(&live, &incremental.events, seq_after_turn1)?;
    Ok(())
}

#[tokio::test]
async fn admin_link_can_stop_hub() -> Result<(), String> {
    let temp = temp_dir()?;
    let mut running = Running::boot(temp.path()).await?;
    let (pool, _events) = running.connect("e2e-stop").await?;
    let reply = rpc(&pool, "e2e-stop", Command::StopHub).await?;
    let stopped = timeout(EVENT_TIMEOUT, running.stop_requested()).await;
    let _ = pool.disconnect("e2e-stop").await;
    running.shutdown_async().await;
    match (reply, stopped) {
        (Reply::Ok, Ok(())) => Ok(()),
        (Reply::Ok, Err(_)) => Err("Hub 未收到停止请求".into()),
        (other, _) => Err(format!("停止 Hub 返回了意外结果: {other:?}")),
    }
}

#[tokio::test]
async fn restart_resume_and_reconnect_catchup() -> Result<(), String> {
    let temp = temp_dir()?;
    let work = temp_dir()?;
    let mut running = Running::boot(temp.path()).await?;
    let turn1 = {
        let (pool, mut events) = running.connect("e2e-admin").await?;
        let result = finish_turn1(&running, &pool, &mut events, work.path()).await;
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
    let token = running.token().to_owned();
    running.shutdown_async().await;
    running = Running::restart(temp.path(), token).await?;
    let result = verify_turn2(&running, &session_id, &external_id, seq_after_turn1).await;
    running.shutdown_async().await;
    result
}

async fn mark_session_running(data_dir: &Path, session_id: &str) -> Result<u64, String> {
    use mesh_server::storage::SqliteStore;
    let store = SqliteStore::open(data_dir)
        .await
        .map_err(|err| err.to_string())?;
    let mut session = store
        .get_session(session_id)
        .await
        .map_err(|err| err.to_string())?
        .ok_or("缺少会话")?;
    session.status = mesh_protocol::SessionStatus::Running;
    store
        .save_session(&session)
        .await
        .map_err(|err| err.to_string())?;
    let seq = store.latest_seq().await.map_err(|err| err.to_string())?;
    drop(store);
    Ok(seq)
}

async fn assert_running_untouched(
    data_dir: &Path,
    session_id: &str,
    expected_seq: u64,
) -> Result<(), String> {
    let store = mesh_server::storage::SqliteStore::open_readonly(data_dir)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(
        store.latest_seq().await.map_err(|err| err.to_string())?,
        expected_seq
    );
    assert_eq!(
        store
            .get_session(session_id)
            .await
            .map_err(|err| err.to_string())?
            .map(|s| s.status),
        Some(mesh_protocol::SessionStatus::Running)
    );
    Ok(())
}

#[tokio::test]
async fn listener_conflict_does_not_recover_another_hubs_active_sessions() -> Result<(), String> {
    let (data, work) = (temp_dir()?, temp_dir()?);
    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = running.connect("e2e-bind").await?;
    let id = create_session(&pool, "e2e-bind", work.path()).await?;
    pool.disconnect("e2e-bind")
        .await
        .map_err(|err| format!("断开连接失败: {err}"))?;
    running.shutdown_async().await;

    // 确认原 Hub 停机并释放独占锁后，再用独立 TcpListener 占住目标端口，验证端口冲突时绝不复位忙碌会话。
    let occupied =
        std::net::TcpListener::bind("127.0.0.1:0").map_err(|err| format!("占位监听失败: {err}"))?;
    let bind = occupied
        .local_addr()
        .map_err(|err| format!("读取占位地址失败: {err}"))?;
    let before = mark_session_running(data.path(), &id).await?;
    let mut config = server_config(data.path());
    config.bind_addr = bind.to_string();
    assert!(matches!(
        mesh_server::start_server(config).await,
        Err(mesh_server::ServerError::Transport(_))
    ));
    assert_running_untouched(data.path(), &id, before).await?;
    drop(occupied);
    Ok(())
}

#[tokio::test]
async fn duplicate_hub_in_same_data_dir_is_blocked_by_lock_without_resetting_sessions()
-> Result<(), String> {
    let (data, work) = (temp_dir()?, temp_dir()?);
    let mut running = Running::boot(data.path()).await?;
    let (pool, mut events) = running.connect("e2e-lock").await?;
    let id = create_session(&pool, "e2e-lock", work.path()).await?;
    // 通过真实 [slow] 回合让该会话处于活跃 Running 态（不破坏 SqliteStore 单写者目录锁），
    // 等待首段 TextDelta 落盘进入阻塞等待后再记录基线序号。
    let (queued, _) = send_text(&pool, "e2e-lock", &id, "[slow]", false).await?;
    assert!(!queued, "空闲时 [slow] 不应排队");
    let slow_deadline = Instant::now() + EVENT_TIMEOUT;
    let (mut saw_start, mut saw_user, mut saw_delta) = (false, false, false);
    while !saw_start || !saw_user || !saw_delta {
        let env = next_relevant(&mut events, slow_deadline, &id).await?;
        if matches!(env.event, Event::TurnStarted { .. }) {
            saw_start = true;
        }
        if is_user(&env, &id, "[slow]") {
            saw_user = true;
        }
        if matches!(&env.event, Event::TextDelta { text } if text.contains("[slow]")) {
            saw_delta = true;
        }
    }
    let before = mesh_server::storage::SqliteStore::open_readonly(data.path())
        .await
        .map_err(|err| err.to_string())?
        .latest_seq()
        .await
        .map_err(|err| err.to_string())?;

    // 同 data_dir 不同端口启动第二个 Hub，必须在打开数据库前被 hub.lock 拦截且不触发 reset_busy_sessions。
    let err = match mesh_server::start_server(server_config(data.path())).await {
        Ok(_) => return Err("同目录双实例不应启动成功".into()),
        Err(err) => err,
    };
    assert!(
        matches!(&err, mesh_server::ServerError::Runtime(msg) if msg.contains("占用")),
        "应被数据目录独占锁拦截: {err}"
    );
    assert_running_untouched(data.path(), &id, before).await?;
    pool.disconnect("e2e-lock")
        .await
        .map_err(|err| format!("断开连接失败: {err}"))?;
    let token = running.token().to_owned();
    running.shutdown_async().await;
    // 停机清理完成后独占锁立即释放，紧接重启零竞态。
    let mut restarted = Running::restart(data.path(), token).await?;
    restarted.shutdown_async().await;
    Ok(())
}

#[cfg(unix)]
fn rewind_timer_fire_at(
    data_dir: &Path,
    session_id: &str,
    task_id: &str,
    delta_ms: i64,
) -> Result<(), String> {
    let path = data_dir
        .join("runtime")
        .join("bg-tasks")
        .join(format!("{session_id}.json"));
    let raw = std::fs::read_to_string(&path).map_err(|e| format!("读取快照失败: {e}"))?;
    let mut doc: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析快照失败: {e}"))?;
    let tasks = doc
        .get_mut("tasks")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or("快照缺少 tasks 数组")?;
    let item = tasks
        .iter_mut()
        .find(|t| t.get("id").and_then(serde_json::Value::as_str) == Some(task_id))
        .ok_or("快照未找到目标定时器")?;
    let cur = item
        .get("fire_at")
        .and_then(serde_json::Value::as_i64)
        .ok_or("定时器缺少 fire_at")?;
    item["fire_at"] = serde_json::json!(cur - delta_ms);
    let updated = serde_json::to_vec(&doc).map_err(|e| format!("序列化快照失败: {e}"))?;
    std::fs::write(&path, updated).map_err(|e| format!("回写快照失败: {e}"))?;
    Ok(())
}

#[cfg(unix)]
async fn bg_list(
    pool: &HubPool,
    hub_id: &str,
    session_id: &str,
) -> Result<Vec<mesh_protocol::BgTaskInfo>, String> {
    Ok(rpc_expect!(
        pool,
        hub_id,
        Command::BgTaskList {
            session_id: session_id.to_owned(),
        },
        Reply::BgTasks { tasks } => tasks
    ))
}

#[cfg(unix)]
#[tokio::test]
async fn hub_restart_restores_bg_tasks_reconciles_commands_and_wakes_overdue_once()
-> Result<(), String> {
    use mesh_protocol::{BgTaskStatus, Event};
    use mesh_server::workspace::{BackgroundTaskManager, external_files};
    use tokio::sync::mpsc;
    use tokio::time::Instant;

    let data = temp_dir()?;
    let work = temp_dir()?;
    let mut running = Running::boot(data.path()).await?;
    let (pool, _) = running.connect("e2e-bg-seed").await?;
    let s_active = create_session(&pool, "e2e-bg-seed", work.path()).await?;
    let s_archived = create_session(&pool, "e2e-bg-seed", work.path()).await?;
    let _ = rpc(
        &pool,
        "e2e-bg-seed",
        Command::ArchiveSession {
            session_id: s_archived.clone(),
            archived: true,
        },
    )
    .await?;
    pool.disconnect("e2e-bg-seed")
        .await
        .map_err(|e| format!("断开初始连接失败: {e}"))?;
    let token = running.token().to_owned();
    running.shutdown_async().await;

    // 模拟停机前落盘：已完成命令、运行中命令、已取消/未来/逾期定时器及已归档会话逾期定时器。
    let run_marker = work.path().join("once.txt");
    let (tx, _) = broadcast::channel(32);
    let pre = BackgroundTaskManager::new(tx, data.path().to_path_buf());
    let (wake_tx, mut wake_rx) = mpsc::unbounded_channel();
    pre.set_wake_callback(std::sync::Arc::new(move |n| {
        let _ = wake_tx.send(n);
        Box::pin(async { Ok(()) })
    }));

    let pre_res = async {
        let done_cmd = pre
            .spawn_command(
                &s_active,
                work.path().to_path_buf(),
                Some("已完成命令".into()),
                "echo bg_done_output".into(),
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        let _ = timeout(EVENT_TIMEOUT, wake_rx.recv())
            .await
            .map_err(|_| "等待已完成命令超时")?;

        let running_cmd = pre
            .spawn_command(
                &s_active,
                work.path().to_path_buf(),
                Some("长跑命令".into()),
                format!("echo ran >> '{}'; sleep 30", run_marker.display()),
                false,
            )
            .await
            .map_err(|e| e.to_string())?;
        let wait_marker = Instant::now() + EVENT_TIMEOUT;
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(20));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while !std::fs::read_to_string(&run_marker).is_ok_and(|content| content.contains("ran")) {
            if Instant::now() >= wait_marker {
                return Err("等待长跑命令写入标记超时".into());
            }
            tick.tick().await;
        }

        let cancelled_tmr = pre
            .schedule_timer(&s_active, Some("取消".into()), 600, "取消后不唤醒".into())
            .await
            .map_err(|e| e.to_string())?;
        let _ = pre.stop(&s_active, &cancelled_tmr.id).await;
        let future_tmr = pre
            .schedule_timer(&s_active, Some("未来".into()), 600, "未来唤醒".into())
            .await
            .map_err(|e| e.to_string())?;
        let overdue_tmr = pre
            .schedule_timer(&s_active, Some("逾期".into()), 30, "补发巡检提醒".into())
            .await
            .map_err(|e| e.to_string())?;
        let archived_tmr = pre
            .schedule_timer(&s_archived, Some("归档".into()), 30, "归档绝不唤醒".into())
            .await
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((
            done_cmd,
            running_cmd,
            cancelled_tmr,
            future_tmr,
            overdue_tmr,
            archived_tmr,
        ))
    }
    .await;
    pre.shutdown().await;
    let (done_cmd, running_cmd, cancelled_tmr, future_tmr, overdue_tmr, archived_tmr) = pre_res?;

    let snap_dir = data.path().join("runtime").join("bg-tasks");
    let canon_snap = std::fs::canonicalize(snap_dir.join(format!("{s_active}.json")))
        .map_err(|e| format!("解析快照路径失败: {e}"))?;
    assert!(external_files::PathPolicy::new(data.path()).is_sensitive(&canon_snap));
    rewind_timer_fire_at(data.path(), &s_active, &overdue_tmr.id, 120_000)?;
    rewind_timer_fire_at(data.path(), &s_archived, &archived_tmr.id, 120_000)?;

    // 第一次重启：核实命令不重跑、逾期只补一次、归档不复活、未来定时器可取消。
    let mut running = Running::restart(data.path(), token.clone()).await?;
    let (pool, mut events) = running.connect("e2e-bg-r1").await?;

    let tasks = bg_list(&pool, "e2e-bg-r1", &s_active).await?;
    let find = |id: &str| {
        tasks
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| format!("重启后缺少任务 {id}"))
    };
    assert_eq!(find(&done_cmd.id)?.status, BgTaskStatus::Completed);
    let interrupted = find(&running_cmd.id)?;
    assert_eq!(interrupted.status, BgTaskStatus::Stopped);
    assert_eq!(interrupted.pid, None);
    let log = rpc_expect!(
        &pool,
        "e2e-bg-r1",
        Command::BgTaskLog {
            session_id: s_active.clone(),
            task_id: running_cmd.id.clone(),
        },
        Reply::BgTaskLog { log, .. } => log
    );
    assert!(log.contains("Hub 重启中断"));
    assert_eq!(find(&cancelled_tmr.id)?.status, BgTaskStatus::Stopped);
    assert_eq!(find(&future_tmr.id)?.status, BgTaskStatus::Running);
    assert_eq!(find(&overdue_tmr.id)?.status, BgTaskStatus::Completed);

    let done_log = rpc_expect!(
        &pool,
        "e2e-bg-r1",
        Command::BgTaskLog {
            session_id: s_active.clone(),
            task_id: done_cmd.id.clone(),
        },
        Reply::BgTaskLog { log, .. } => log
    );
    assert!(done_log.contains("bg_done_output"));

    assert!(bg_list(&pool, "e2e-bg-r1", &s_archived).await?.is_empty());
    assert!(!snap_dir.join(format!("{s_archived}.json")).exists());

    rpc_expect!(
        &pool,
        "e2e-bg-r1",
        Command::BgTaskStop {
            session_id: s_active.clone(),
            task_id: future_tmr.id.clone(),
        },
        Reply::Ok => ()
    );

    // 先查历史，若补发回合尚未结束则通过事件通道等待 TurnFinished（禁用固定 sleep）。
    let mut active_events = session_events(&pool, "e2e-bg-r1", &s_active).await?.1;
    let has_done = |evs: &[mesh_protocol::EventEnvelope]| {
        evs.iter()
            .any(|e| matches!(e.event, Event::TurnFinished { ok: true, .. }))
    };
    if !has_done(&active_events) {
        wait_turn_ok(&mut events, &s_active, EVENT_TIMEOUT).await?;
        active_events = session_events(&pool, "e2e-bg-r1", &s_active).await?.1;
    }
    let count_overdue = |evs: &[mesh_protocol::EventEnvelope]| {
        evs.iter()
            .filter(|e| {
                matches!(&e.event, Event::UserMessage { text, .. } if text.contains("已逾期") && text.contains("补发巡检提醒"))
            })
            .count()
    };
    assert_eq!(
        count_overdue(&active_events),
        1,
        "逾期定时器必须且只能补发一次"
    );
    let archived_events = session_events(&pool, "e2e-bg-r1", &s_archived).await?.1;
    assert!(
        archived_events.iter().all(|e| {
            !matches!(
                e.event,
                Event::UserMessage { .. } | Event::TurnStarted { .. }
            )
        }),
        "已归档会话绝不能被逾期定时器唤醒"
    );
    let marker_lines = std::fs::read_to_string(&run_marker)
        .map_err(|e| format!("读取标记文件失败: {e}"))?
        .lines()
        .count();
    assert_eq!(marker_lines, 1, "重启后长跑命令绝不能被重复执行");

    pool.disconnect("e2e-bg-r1")
        .await
        .map_err(|e| format!("断开第 1 次重启连接失败: {e}"))?;
    running.shutdown_async().await;

    // 第二次重启：逾期不重放，已取消未来定时器不复活。
    let mut running2 = Running::restart(data.path(), token).await?;
    let (pool2, mut events2) = running2.connect("e2e-bg-r2").await?;
    let tasks2 = bg_list(&pool2, "e2e-bg-r2", &s_active).await?;
    assert_eq!(
        tasks2
            .iter()
            .find(|t| t.id == future_tmr.id)
            .map(|t| t.status),
        Some(BgTaskStatus::Stopped)
    );
    // 发送一次轻量探针回合作为确定性同步屏障：等服务端完成探针 TurnFinished，
    // 确保任何已入队或异步排空的重启补发消息均已落盘，再断言逾期补发次数仍严格为 1。
    send_text(&pool2, "e2e-bg-r2", &s_active, "bg-r2-sync-probe", false).await?;
    let probe_turn =
        collect_own_turn(&mut events2, &s_active, "bg-r2-sync-probe", EVENT_TIMEOUT).await?;
    ensure_finished_ok(&probe_turn, &s_active)?;
    let active_events2 = session_events(&pool2, "e2e-bg-r2", &s_active).await?.1;
    assert_eq!(
        count_overdue(&active_events2),
        1,
        "二次重启后逾期定时器绝不能重复补发"
    );

    pool2
        .disconnect("e2e-bg-r2")
        .await
        .map_err(|e| format!("断开第 2 次重启连接失败: {e}"))?;
    running2.shutdown_async().await;
    Ok(())
}
