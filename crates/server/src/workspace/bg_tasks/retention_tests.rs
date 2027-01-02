use std::path::Path;

use super::recovery::INTERRUPTED_LOG_NOTE;
use super::recovery_tests::{RecoveryHarness, snapshot_file, write_snapshot};
use super::store::{PersistedTask, SessionSnapshot};
use super::tests::TestDir;
use super::*;

fn read_snapshot(data_dir: &Path, session_id: &str) -> Result<SessionSnapshot, String> {
    let bytes = std::fs::read(snapshot_file(data_dir, session_id)).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn finished_cmd_record(id: &str, started_at: i64, finished_at: i64) -> PersistedTask {
    PersistedTask {
        dispatch_id: None,
        id: id.into(),
        name: id.into(),
        kind: BgTaskKind::Command,
        command: "echo ok".into(),
        status: BgTaskStatus::Completed,
        pid: None,
        pid_start: None,
        exit_code: Some(0),
        started_at,
        finished_at: Some(finished_at),
        fire_at: None,
        log: format!("log-{id}\n"),
        log_truncated: false,
        wake_pending: None,
        resume: None,
    }
}

fn timer_record(
    id: &str,
    prompt: &str,
    status: BgTaskStatus,
    started_at: i64,
    finished_at: Option<i64>,
    fire_at: i64,
) -> PersistedTask {
    PersistedTask {
        dispatch_id: None,
        id: id.into(),
        name: id.into(),
        kind: BgTaskKind::Timer,
        command: prompt.into(),
        status,
        pid: None,
        pid_start: None,
        exit_code: None,
        started_at,
        finished_at,
        fire_at: Some(fire_at),
        log: String::new(),
        log_truncated: false,
        wake_pending: None,
        resume: None,
    }
}

async fn wait_task_exit(task: &Arc<ManagedTask>) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(2), task.cancel.closed())
        .await
        .map_err(|_| "等待任务协程退出超时".to_owned())
}

async fn schedule_timer_ref(
    mgr: &Arc<BackgroundTaskManager>,
    session_id: &str,
    name: &str,
    delay: Duration,
    prompt: &str,
) -> Result<(BgTaskInfo, Arc<ManagedTask>), String> {
    let info = mgr
        .schedule_timer_duration(session_id, Some(name.into()), delay, prompt.into())
        .await
        .map_err(|e| e.to_string())?;
    let task_ref = mgr
        .find_task(session_id, &info.id)
        .await
        .map_err(|e| e.to_string())?;
    Ok((info, task_ref))
}

fn has_status(list: &[BgTaskInfo], id: &str, status: BgTaskStatus) -> bool {
    list.iter().any(|t| t.id == id && t.status == status)
}

async fn read_log_ok(
    mgr: &BackgroundTaskManager,
    session_id: &str,
    task_id: &str,
) -> Result<String, String> {
    Ok(mgr
        .read_log(session_id, task_id, 4096)
        .await
        .map_err(|e| e.to_string())?
        .0)
}

async fn fill_stopped_timers(
    mgr: &Arc<BackgroundTaskManager>,
    session_id: &str,
    count: usize,
) -> Result<Vec<String>, String> {
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let (info, task_ref) = schedule_timer_ref(
            mgr,
            session_id,
            &format!("短任务-{i}"),
            Duration::from_secs(10),
            &format!("短提醒-{i}"),
        )
        .await?;
        let _ = mgr
            .stop(session_id, &info.id)
            .await
            .map_err(|e| e.to_string())?;
        wait_task_exit(&task_ref).await?;
        ids.push(info.id);
    }
    Ok(ids)
}

#[tokio::test(start_paused = true)]
async fn long_running_timer_finishing_after_history_cap_is_retained_without_duplicate_wake()
-> Result<(), String> {
    let data = TestDir::new("ret-long-timer");
    let mut h1 = RecoveryHarness::open(data.path());

    // 先创建长定时任务（位于列表最前），再在其运行期间结束满额 20 条短定时任务。
    let (long, long_ref) = schedule_timer_ref(
        &h1.mgr,
        "s1",
        "长定时",
        Duration::from_secs(30),
        "长任务到点唤醒",
    )
    .await?;
    let short_ids = fill_stopped_timers(&h1.mgr, "s1", MAX_FINISHED_PER_SESSION).await?;

    // 推进虚拟时钟触发长定时任务；即使同毫秒内已有 20 条结束记录，刚完成的长任务仍须保留。
    tokio::time::advance(Duration::from_secs(30)).await;
    let notice = h1.recv_wake().await?;
    wait_task_exit(&long_ref).await?;
    assert!(notice.message.contains(&long.id) && notice.message.contains("长任务到点唤醒"));
    assert!(h1.wake_rx.try_recv().is_err(), "长定时任务只能唤醒一次");

    let list = h1.mgr.list("s1").await;
    assert_eq!(list.len(), MAX_FINISHED_PER_SESSION);
    assert!(
        has_status(&list, &long.id, BgTaskStatus::Completed),
        "刚完成的长定时任务不应被历史上限过早裁剪"
    );
    assert!(
        !list.iter().any(|t| t.id == short_ids[0]),
        "应淘汰最早结束的历史记录"
    );

    let snap = read_snapshot(data.path(), "s1")?;
    assert!(
        snap.tasks
            .iter()
            .any(|t| t.id == long.id && t.status == BgTaskStatus::Completed),
        "磁盘快照必须保留刚完成的长定时任务"
    );

    // 重启后长定时任务仍可回看，且不再重复唤醒。
    let mut h2 = RecoveryHarness::open(data.path());
    h2.mgr.restore(&["s1".into()]).await;
    assert!(
        h2.wake_rx.try_recv().is_err(),
        "已完成长定时重启后不应重复唤醒"
    );
    assert!(has_status(
        &h2.mgr.list("s1").await,
        &long.id,
        BgTaskStatus::Completed
    ));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cancel_long_timer_at_history_cap_stays_stopped_and_never_wakes_after_restart()
-> Result<(), String> {
    let data = TestDir::new("ret-cancel-long");
    let mut h1 = RecoveryHarness::open(data.path());

    let (long, long_ref) = schedule_timer_ref(
        &h1.mgr,
        "s1",
        "待取消长定时",
        Duration::from_secs(60),
        "取消后绝不唤醒",
    )
    .await?;
    let _ = fill_stopped_timers(&h1.mgr, "s1", MAX_FINISHED_PER_SESSION).await?;

    let stopped = h1
        .mgr
        .stop("s1", &long.id)
        .await
        .map_err(|e| e.to_string())?;
    wait_task_exit(&long_ref).await?;
    assert_eq!(stopped.status, BgTaskStatus::Stopped);

    let list = h1.mgr.list("s1").await;
    assert_eq!(list.len(), MAX_FINISHED_PER_SESSION);
    assert!(
        has_status(&list, &long.id, BgTaskStatus::Stopped),
        "刚取消的长定时任务应按结束时刻保留"
    );

    tokio::time::advance(Duration::from_secs(120)).await;
    assert!(h1.wake_rx.try_recv().is_err(), "取消后不得触发唤醒");

    // 模拟重启且原定 fire_at 已过期：磁盘中状态为 Stopped，重启绝不补发唤醒。
    let mut snap = read_snapshot(data.path(), "s1")?;
    let entry = snap
        .tasks
        .iter_mut()
        .find(|t| t.id == long.id)
        .ok_or("磁盘快照缺少已取消长定时任务")?;
    assert_eq!(entry.status, BgTaskStatus::Stopped);
    entry.fire_at = Some(crate::util::now_ms() - 30_000);
    write_snapshot(data.path(), "s1", snap.tasks);

    let mut h2 = RecoveryHarness::open(data.path());
    h2.mgr.restore(&["s1".into()]).await;
    assert!(
        h2.wake_rx.try_recv().is_err(),
        "已取消定时器即使原定时间已过，重启后绝不补发唤醒"
    );
    assert!(has_status(
        &h2.mgr.list("s1").await,
        &long.id,
        BgTaskStatus::Stopped
    ));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn restart_overdue_timer_survives_full_history_cap_and_wakes_once() -> Result<(), String> {
    let data = TestDir::new("ret-overdue-cap");
    let now = crate::util::now_ms();

    // 场景 1：逾期定时器位于快照首位，其后紧跟满额 20 条已完成历史记录。
    let mut tasks = vec![timer_record(
        "tmr-overdue-cap",
        "检查发布状态",
        BgTaskStatus::Running,
        now - 120_000,
        None,
        now - 65_000,
    )];
    for i in 0..MAX_FINISHED_PER_SESSION {
        let base = now - 50_000 + (i as i64) * 1_000;
        tasks.push(finished_cmd_record(
            &format!("bg-hist-{i}"),
            base - 500,
            base,
        ));
    }
    write_snapshot(data.path(), "s1", tasks);

    let mut h1 = RecoveryHarness::open(data.path());
    h1.mgr.restore(&["s1".into()]).await;

    let wake = h1.recv_wake().await?;
    assert_eq!(wake.session_id, "s1");
    assert!(
        wake.message.contains("已逾期")
            && wake.message.contains("tmr-overdue-cap")
            && wake.message.contains("检查发布状态")
    );
    assert!(h1.wake_rx.try_recv().is_err(), "逾期定时器只能补发一次");

    let list = h1.mgr.list("s1").await;
    assert_eq!(list.len(), MAX_FINISHED_PER_SESSION);
    assert!(has_status(
        &list,
        "tmr-overdue-cap",
        BgTaskStatus::Completed
    ));
    assert!(!list.iter().any(|t| t.id == "bg-hist-0"));
    assert!(
        read_log_ok(&h1.mgr, "s1", "tmr-overdue-cap")
            .await?
            .contains("已逾期")
    );

    // 同实例二次 restore 与再次重启均不重复补发。
    h1.mgr.restore(&["s1".into()]).await;
    assert!(h1.wake_rx.try_recv().is_err());
    tokio::time::timeout(Duration::from_secs(3), h1.mgr.shutdown())
        .await
        .map_err(|e| e.to_string())?;

    let mut h2 = RecoveryHarness::open(data.path());
    h2.mgr.restore(&["s1".into()]).await;
    assert!(
        h2.wake_rx.try_recv().is_err(),
        "二次重启绝不重复补发逾期唤醒"
    );
    assert!(has_status(
        &h2.mgr.list("s1").await,
        "tmr-overdue-cap",
        BgTaskStatus::Completed
    ));

    // 历史记录完成于同一毫秒，或系统时钟回拨，均不能吞掉刚核实的逾期唤醒。
    for (session, finished) in [("same", now), ("rollback", now + 60_000)] {
        let root = TestDir::new(session);
        let mut rows = vec![timer_record(
            "overdue",
            "补发",
            BgTaskStatus::Running,
            now - 120_000,
            None,
            now - 10_000,
        )];
        rows.extend(
            (0..MAX_FINISHED_PER_SESSION)
                .map(|i| finished_cmd_record(&format!("hist-{i}"), now - 1_000, finished)),
        );
        write_snapshot(root.path(), session, rows);
        let mut first = RecoveryHarness::open(root.path());
        first.mgr.restore(&[session.into()]).await;
        let notice = first.recv_wake().await?;
        assert!(notice.message.contains("overdue") && notice.message.contains("已逾期"));
        assert!(first.wake_rx.try_recv().is_err());
        tokio::time::timeout(Duration::from_secs(3), first.mgr.shutdown())
            .await
            .map_err(|e| e.to_string())?;
        let mut second = RecoveryHarness::open(root.path());
        second.mgr.restore(&[session.into()]).await;
        assert!(second.wake_rx.try_recv().is_err());
        assert!(has_status(
            &second.mgr.list(session).await,
            "overdue",
            BgTaskStatus::Completed
        ));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn restart_at_history_cap_keeps_interrupted_cmd_skips_cancelled_and_orders_by_finished_at()
-> Result<(), String> {
    let data = TestDir::new("ret-mixed-restart");
    let marker = data.path().join("must-not-rerun.txt");
    let now = crate::util::now_ms();

    // 1. 混合恢复：遗留运行中命令 + 逾期定时器 + 已取消定时器 + 未来定时器 + 19 条历史任务。
    let mut mixed = vec![
        PersistedTask {
            dispatch_id: None,
            id: "bg-long-stale".into(),
            name: "长跑构建".into(),
            kind: BgTaskKind::Command,
            command: format!("echo ran > '{}'", marker.display()),
            status: BgTaskStatus::Running,
            pid: Some(std::process::id()),
            pid_start: None,
            exit_code: None,
            started_at: now - 200_000,
            finished_at: None,
            fire_at: None,
            log: "step 1 ok\n".into(),
            log_truncated: false,
            wake_pending: None,
            resume: None,
        },
        timer_record(
            "tmr-overdue-mix",
            "核对部署",
            BgTaskStatus::Running,
            now - 190_000,
            None,
            now - 30_000,
        ),
        timer_record(
            "tmr-cancelled-mix",
            "绝不补发",
            BgTaskStatus::Stopped,
            now - 180_000,
            Some(now - 5_000),
            now - 10_000,
        ),
        timer_record(
            "tmr-future-mix",
            "按时提醒",
            BgTaskStatus::Running,
            now - 170_000,
            None,
            now + 10_000,
        ),
    ];
    for i in 0..(MAX_FINISHED_PER_SESSION - 1) {
        let fin = now - 100_000 + (i as i64) * 1_000;
        mixed.push(finished_cmd_record(&format!("bg-old-{i}"), fin - 500, fin));
    }
    write_snapshot(data.path(), "s-mix", mixed);

    let mut hm = RecoveryHarness::open(data.path());
    hm.mgr.restore(&["s-mix".into()]).await;

    assert!(!marker.exists(), "重启恢复绝不能重跑遗留命令");
    let overdue = hm.recv_wake().await?;
    assert!(overdue.message.contains("tmr-overdue-mix") && overdue.message.contains("已逾期"));
    assert!(
        hm.wake_rx.try_recv().is_err(),
        "已取消与中断命令均不得触发唤醒"
    );

    let list = hm.mgr.list("s-mix").await;
    assert_eq!(list.len(), MAX_FINISHED_PER_SESSION + 1);
    let stale = list
        .iter()
        .find(|t| t.id == "bg-long-stale")
        .ok_or("重启中断的长跑命令不应被历史上限裁剪")?;
    assert_eq!(stale.status, BgTaskStatus::Stopped);
    assert_eq!(stale.pid, None);
    let stale_log = read_log_ok(&hm.mgr, "s-mix", "bg-long-stale").await?;
    assert!(stale_log.contains("step 1 ok") && stale_log.contains(INTERRUPTED_LOG_NOTE));
    assert!(has_status(
        &list,
        "tmr-overdue-mix",
        BgTaskStatus::Completed
    ));
    assert!(has_status(
        &list,
        "tmr-cancelled-mix",
        BgTaskStatus::Stopped
    ));
    assert!(has_status(&list, "tmr-future-mix", BgTaskStatus::Running));
    assert!(!list.iter().any(|t| t.id == "bg-old-0"));
    assert!(!list.iter().any(|t| t.id == "bg-old-1"));

    // 推进时钟触发未来定时器，完成后按完成时刻保留并淘汰下一条最旧记录。
    tokio::time::advance(Duration::from_secs(11)).await;
    let on_time = hm.recv_wake().await?;
    assert!(on_time.message.contains("tmr-future-mix") && !on_time.message.contains("已逾期"));
    assert!(hm.wake_rx.try_recv().is_err());

    let after_future = hm.mgr.list("s-mix").await;
    assert_eq!(after_future.len(), MAX_FINISHED_PER_SESSION);
    assert!(has_status(
        &after_future,
        "tmr-future-mix",
        BgTaskStatus::Completed
    ));
    assert!(!after_future.iter().any(|t| t.id == "bg-old-2"));

    // 2. 纯历史超额快照：按完成时刻而非启动顺序/数组位置保留。
    let mut unordered = vec![finished_cmd_record(
        "bg-early-start-late-finish",
        now - 500_000,
        now - 100,
    )];
    for i in 0..MAX_FINISHED_PER_SESSION {
        let fin = now - 90_000 + (i as i64) * 1_000;
        unordered.push(finished_cmd_record(&format!("bg-mid-{i}"), fin - 500, fin));
    }
    unordered.push(finished_cmd_record(
        "bg-late-start-early-finish",
        now - 50_000,
        now - 95_000,
    ));
    write_snapshot(data.path(), "s-order", unordered);

    let ho = RecoveryHarness::open(data.path());
    ho.mgr.restore(&["s-order".into()]).await;
    let ordered = ho.mgr.list("s-order").await;
    assert_eq!(ordered.len(), MAX_FINISHED_PER_SESSION);
    assert!(
        ordered.iter().any(|t| t.id == "bg-early-start-late-finish"),
        "早启动晚完成的长任务应按完成时刻保留"
    );
    assert!(
        !ordered.iter().any(|t| t.id == "bg-late-start-early-finish"),
        "完成时刻最早的记录应优先裁剪"
    );
    assert!(!ordered.iter().any(|t| t.id == "bg-mid-0"));
    Ok(())
}
