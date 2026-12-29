use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;

use futures_util::poll;
use tokio::sync::{mpsc, oneshot};

use super::*;
pub(super) use crate::workspace::test_support::TestDir;

struct Harness {
    data_dir: TestDir,
    mgr: Arc<BackgroundTaskManager>,
    wake_rx: mpsc::UnboundedReceiver<BgWakeNotice>,
    ev_rx: broadcast::Receiver<EventEnvelope>,
}

impl Harness {
    fn new() -> Self {
        let data_dir = TestDir::new("unit");
        let (tx, ev_rx) = broadcast::channel(32);
        let mgr = BackgroundTaskManager::new(tx, data_dir.path().to_path_buf());
        let (wake_tx, wake_rx) = mpsc::unbounded_channel();
        let mgr_cb = Arc::downgrade(&mgr);
        mgr.set_wake_callback(Arc::new(move |n| {
            assert!(
                mgr_cb
                    .upgrade()
                    .expect("管理器应存活")
                    .tasks
                    .try_lock()
                    .is_ok(),
                "唤醒回调不应在全局任务表锁下执行"
            );
            let _ = wake_tx.send(n);
            Box::pin(std::future::ready(Ok(())))
        }));
        Self {
            data_dir,
            mgr,
            wake_rx,
            ev_rx,
        }
    }

    fn snapshot_path(&self, session_id: &str) -> PathBuf {
        self.data_dir
            .path()
            .join("runtime")
            .join("bg-tasks")
            .join(format!("{session_id}.json"))
    }

    async fn schedule_timer(
        &self,
        session_id: &str,
        name: &str,
        delay: Duration,
        prompt: &str,
    ) -> Result<(BgTaskInfo, Arc<ManagedTask>, Arc<Mutex<()>>), String> {
        let info = self
            .mgr
            .schedule_timer_duration(session_id, Some(name.into()), delay, prompt.into())
            .await
            .map_err(|e| e.to_string())?;
        let (task, wake_gate) = {
            let guard = self.mgr.tasks.lock().await;
            let bucket = guard
                .get(session_id)
                .ok_or_else(|| "会话任务桶缺失".to_owned())?;
            let task = bucket
                .items
                .iter()
                .find(|t| t.id == info.id)
                .cloned()
                .ok_or_else(|| "任务未注册".to_owned())?;
            (task, Arc::clone(&bucket.wake_gate))
        };
        Ok((info, task, wake_gate))
    }

    async fn recv_wake(&mut self) -> Result<BgWakeNotice, String> {
        tokio::time::timeout(Duration::from_secs(3), self.wake_rx.recv())
            .await
            .map_err(|_| "等待唤醒超时".to_owned())?
            .ok_or_else(|| "唤醒通道关闭".to_owned())
    }

    fn drain_changed(&mut self, session_id: &str) -> usize {
        let mut count = 0;
        while let Ok(env) = self.ev_rx.try_recv() {
            if env.session_id.as_deref() == Some(session_id)
                && matches!(env.event, Event::BgTasksChanged)
            {
                count += 1;
            }
        }
        count
    }
}

// 时间由测试推进，等到定时器实际进入终态落盘提交前（不依赖旧的 wake_gate 抢锁顺序）。
async fn wait_for_due_commit(task: &Arc<ManagedTask>) {
    tokio::time::advance(Duration::from_millis(100)).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !task
        .due_commit_entered
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        assert!(std::time::Instant::now() < deadline, "定时器未进入终态提交");
        tokio::task::yield_now().await;
    }
}

async fn wait_task_exit(task: &Arc<ManagedTask>) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(2), task.cancel.closed())
        .await
        .map_err(|_| "等待任务协程退出超时".to_owned())
}

#[tokio::test]
async fn bg_command_captures_output_and_triggers_wake_notice() -> Result<(), String> {
    let mut h = Harness::new();
    let work_dir = TestDir::new("cmd-work");
    let info = h
        .mgr
        .spawn_command(
            "s1",
            work_dir.path().to_path_buf(),
            Some("打印测试".into()),
            "echo hello_mesh_bg".into(),
            true,
        )
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(info.status, BgTaskStatus::Running);
    let task = h
        .mgr
        .find_task("s1", &info.id)
        .await
        .map_err(|e| e.to_string())?;

    let notice = h.recv_wake().await?;
    wait_task_exit(&task).await?;
    assert_eq!(notice.session_id, "s1");
    assert!(notice.message.contains("打印测试"));
    assert!(notice.message.contains("hello_mesh_bg"));

    let (log, _) = h
        .mgr
        .read_log("s1", &info.id, 4096)
        .await
        .map_err(|e| e.to_string())?;
    assert!(log.contains("hello_mesh_bg"));

    let after_stop = h
        .mgr
        .stop("s1", &info.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(after_stop.status, BgTaskStatus::Completed);
    assert_eq!(after_stop.exit_code, Some(0));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn bg_timer_fires_and_cancel_suppresses_wakeup() -> Result<(), String> {
    let mut h = Harness::new();
    let (t1, t1_ref, _) = h
        .schedule_timer("s1", "短定时器", Duration::from_millis(40), "检查构建结果")
        .await?;
    let (t2, t2_ref, _) = h
        .schedule_timer("s1", "取消定时器", Duration::from_millis(120), "不应触发")
        .await?;
    let stopped = h.mgr.stop("s1", &t2.id).await.map_err(|e| e.to_string())?;
    assert_eq!(stopped.status, BgTaskStatus::Stopped);
    wait_task_exit(&t2_ref).await?;

    tokio::time::advance(Duration::from_millis(40)).await;
    let notice = h.recv_wake().await?;
    wait_task_exit(&t1_ref).await?;
    assert_eq!(notice.session_id, "s1");
    assert!(notice.message.contains(&t1.id));
    assert!(notice.message.contains("检查构建结果"));

    tokio::time::advance(Duration::from_millis(200)).await;
    assert!(h.wake_rx.try_recv().is_err(), "已取消的定时器不应再次唤醒");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn archive_and_due_conflict_never_wakes_after_stop_for_session() -> Result<(), String> {
    let mut h = Harness::new();
    let (_, task, _wake_gate) = h
        .schedule_timer(
            "s1",
            "归档冲突",
            Duration::from_millis(100),
            "归档后不应唤醒",
        )
        .await?;

    // 占住全局任务表锁，显式确认归档先排队，再推进虚拟时钟让定时器到点并排队其后。
    let guard = h.mgr.tasks.lock().await;
    let mut archive_fut = Box::pin(h.mgr.stop_for_session("s1"));
    assert!(poll!(archive_fut.as_mut()).is_pending());

    wait_for_due_commit(&task).await;
    drop(guard);

    tokio::time::timeout(Duration::from_secs(2), archive_fut)
        .await
        .map_err(|_| "归档执行超时".to_owned())?;
    wait_task_exit(&task).await?;

    assert!(
        h.wake_rx.try_recv().is_err(),
        "会话归档完成后，同一计时器不应再触发唤醒"
    );
    assert_eq!(task.snapshot().status, BgTaskStatus::Stopped);
    assert!(h.mgr.list("s1").await.is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stop_and_due_conflict_guarantees_single_terminal_state() -> Result<(), String> {
    let mut h = Harness::new();
    let (timer, task, _wake_gate) = h
        .schedule_timer(
            "s1",
            "取消冲突",
            Duration::from_millis(100),
            "停止后不应唤醒",
        )
        .await?;
    let _ = h.drain_changed("s1");

    // 占住全局任务表锁，显式确认 stop 先排队，再推进虚拟时钟让到点路径紧随竞争。
    let guard = h.mgr.tasks.lock().await;
    let mut stop_fut = Box::pin(h.mgr.stop("s1", &timer.id));
    assert!(poll!(stop_fut.as_mut()).is_pending());

    wait_for_due_commit(&task).await;
    drop(guard);

    let stopped = tokio::time::timeout(Duration::from_secs(2), stop_fut)
        .await
        .map_err(|_| "stop 执行超时".to_owned())?
        .map_err(|e| e.to_string())?;
    wait_task_exit(&task).await?;

    assert_eq!(stopped.status, BgTaskStatus::Stopped);
    assert!(stopped.finished_at.is_some());
    assert_eq!(h.drain_changed("s1"), 1);

    let current = task.snapshot();
    assert_eq!(current.status, BgTaskStatus::Stopped);
    assert_eq!(current.finished_at, stopped.finished_at);
    assert!(
        h.wake_rx.try_recv().is_err(),
        "stop 返回 Stopped 后绝不能再触发唤醒"
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn due_before_stop_keeps_completed_without_reversal() -> Result<(), String> {
    let mut h = Harness::new();
    let (timer, task, _) = h
        .schedule_timer("s1", "已到点定时", Duration::from_millis(50), "只唤醒一次")
        .await?;

    tokio::time::advance(Duration::from_millis(50)).await;
    let notice = h.recv_wake().await?;
    wait_task_exit(&task).await?;
    assert!(notice.message.contains(&timer.id));

    let completed = task.snapshot();
    assert_eq!(completed.status, BgTaskStatus::Completed);
    let _ = h.drain_changed("s1");

    let after_stop = h
        .mgr
        .stop("s1", &timer.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(after_stop.status, BgTaskStatus::Completed);
    assert_eq!(after_stop.finished_at, completed.finished_at);
    assert_eq!(h.drain_changed("s1"), 0);

    tokio::time::advance(Duration::from_millis(200)).await;
    assert!(h.wake_rx.try_recv().is_err(), "同一计时器不应重复唤醒");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn zero_delay_cancel_before_first_poll_never_wakes() -> Result<(), String> {
    let mut h = Harness::new();
    let (timer, task, _) = h
        .schedule_timer("s1", "零延迟立即取消", Duration::ZERO, "不应触发")
        .await?;
    let _ = h.drain_changed("s1");

    // 首次轮询前取消，sleep(0) 与 cancel 同时就绪时取消必须胜出且不漏收。
    let stopped = h
        .mgr
        .stop("s1", &timer.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(stopped.status, BgTaskStatus::Stopped);
    assert_eq!(h.drain_changed("s1"), 1);

    let stopped_again = h
        .mgr
        .stop("s1", &timer.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(stopped_again.status, BgTaskStatus::Stopped);
    assert_eq!(stopped_again.finished_at, stopped.finished_at);
    assert_eq!(h.drain_changed("s1"), 0);

    wait_task_exit(&task).await?;
    assert!(h.wake_rx.try_recv().is_err(), "立即取消后不应唤醒");
    assert_eq!(h.drain_changed("s1"), 0);
    assert_eq!(task.snapshot().status, BgTaskStatus::Stopped);
    assert_eq!(task.snapshot().finished_at, stopped.finished_at);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_immediately_after_schedule_never_missed() -> Result<(), String> {
    let mut h = Harness::new();
    let (_, task, _) = h
        .schedule_timer(
            "s1",
            "即时关闭",
            Duration::from_millis(100),
            "关闭后不应唤醒",
        )
        .await?;

    h.mgr.begin_shutdown();
    wait_task_exit(&task).await?;
    tokio::time::advance(Duration::from_millis(200)).await;

    assert!(
        h.wake_rx.try_recv().is_err(),
        "停机通知不应漏收，定时器不应再唤醒"
    );
    assert_eq!(task.snapshot().status, BgTaskStatus::Stopped);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn same_name_timers_are_isolated_per_session() -> Result<(), String> {
    let mut h = Harness::new();
    let (s1_timer, s1_ref, _) = h
        .schedule_timer("s1", "CI 检查", Duration::from_millis(80), "检查 s1")
        .await?;
    let (s2_timer, s2_ref, _) = h
        .schedule_timer("s2", "CI 检查", Duration::from_millis(80), "检查 s2")
        .await?;

    let cross = h.mgr.stop("s2", &s1_timer.id).await;
    assert!(matches!(cross, Err(WorkspaceError::TaskNotFound(_))));

    let s1_stopped = h
        .mgr
        .stop("s1", &s1_timer.id)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(s1_stopped.status, BgTaskStatus::Stopped);
    h.mgr.stop_for_session("s1").await;
    wait_task_exit(&s1_ref).await?;
    assert!(h.mgr.list("s1").await.is_empty());
    assert_eq!(h.mgr.list("s2").await.len(), 1);
    assert_eq!(h.mgr.list("s2").await[0].status, BgTaskStatus::Running);

    tokio::time::advance(Duration::from_millis(80)).await;
    let notice = h.recv_wake().await?;
    wait_task_exit(&s2_ref).await?;
    assert_eq!(notice.session_id, "s2");
    assert!(notice.message.contains(&s2_timer.id));
    assert!(notice.message.contains("检查 s2"));
    assert!(h.wake_rx.try_recv().is_err(), "s1 不应产生任何唤醒");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stop_for_session_preserves_completed_and_stops_running() -> Result<(), String> {
    let mut h = Harness::new();
    let (done_info, done_ref, _) = h
        .schedule_timer("s1", "先完成", Duration::from_millis(30), "先到点")
        .await?;
    let (_, running_ref, _) = h
        .schedule_timer("s1", "后运行", Duration::from_millis(120), "归档前未到点")
        .await?;

    tokio::time::advance(Duration::from_millis(30)).await;
    let first = h.recv_wake().await?;
    wait_task_exit(&done_ref).await?;
    assert!(first.message.contains(&done_info.id));
    let done_at = done_ref.snapshot().finished_at;

    h.mgr.stop_for_session("s1").await;
    wait_task_exit(&running_ref).await?;
    assert_eq!(done_ref.snapshot().status, BgTaskStatus::Completed);
    assert_eq!(done_ref.snapshot().finished_at, done_at);
    assert_eq!(running_ref.snapshot().status, BgTaskStatus::Stopped);

    tokio::time::advance(Duration::from_millis(200)).await;
    assert!(
        h.wake_rx.try_recv().is_err(),
        "归档后未到点定时器不应再唤醒"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_waits_for_inflight_wake_outside_tasks_lock() -> Result<(), String> {
    let data_dir = TestDir::new("inflight-archive");
    let (tx, _rx) = broadcast::channel(16);
    let mgr = BackgroundTaskManager::new(tx, data_dir.path().to_path_buf());
    let (entered_tx, entered_rx) = oneshot::channel();
    let entered_tx = StdMutex::new(Some(entered_tx));
    let (release_tx, release_rx) = std_mpsc::channel();
    let release_rx = StdMutex::new(release_rx);
    let order = Arc::new(StdMutex::new(Vec::new()));

    let mgr_cb = Arc::downgrade(&mgr);
    let order_cb = Arc::clone(&order);
    mgr.set_wake_callback(Arc::new(move |_| {
        assert!(
            mgr_cb
                .upgrade()
                .expect("管理器应存活")
                .tasks
                .try_lock()
                .is_ok(),
            "唤醒回调执行期间全局任务表锁必须处于释放状态"
        );
        if let Some(tx) = crate::util::lock_unpoisoned(&entered_tx).take() {
            let _ = tx.send(());
        }
        let _ = crate::util::lock_unpoisoned(&release_rx).recv_timeout(Duration::from_secs(2));
        crate::util::lock_unpoisoned(&order_cb).push("wake_done");
        Box::pin(std::future::ready(Ok(())))
    }));

    let info = mgr
        .schedule_timer_duration("s1", Some("在途唤醒".into()), Duration::ZERO, "触发".into())
        .await
        .map_err(|e| e.to_string())?;
    let task = mgr
        .find_task("s1", &info.id)
        .await
        .map_err(|e| e.to_string())?;

    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .map_err(|_| "等待进入唤醒回调超时".to_owned())?
        .map_err(|_| "进入唤醒通道关闭".to_owned())?;

    // 唤醒回调在途时，全局任务表可正常查询，但同会话归档必须等待该唤醒完成。
    assert_eq!(mgr.list("s1").await.len(), 1);
    let mut archive_fut = Box::pin(mgr.stop_for_session("s1"));
    assert!(poll!(archive_fut.as_mut()).is_pending());
    assert!(mgr.list("s1").await.is_empty());

    let _ = release_tx.send(());
    tokio::time::timeout(Duration::from_secs(2), archive_fut)
        .await
        .map_err(|_| "等待归档完成超时".to_owned())?;
    crate::util::lock_unpoisoned(&order).push("archive_done");
    wait_task_exit(&task).await?;

    let recorded = crate::util::lock_unpoisoned(&order).clone();
    assert_eq!(recorded, vec!["wake_done", "archive_done"]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn in_process_timer_uses_monotonic_deadline_despite_wall_clock_jumps() -> Result<(), String> {
    clock::set_wall_skew_for_test(0);
    let mut h = Harness::new();
    let (t1, t1_ref, _) = h
        .schedule_timer("s1", "防时钟跳变", Duration::from_secs(10), "准时唤醒")
        .await?;

    // 墙钟突然前跳 +2 小时：进程内新建定时器不得提前抢跑。
    clock::set_wall_skew_for_test(7_200_000);
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    assert!(h.wake_rx.try_recv().is_err(), "墙钟前跳不得抢跑");

    // 墙钟突然回拨 -2 小时：进程内新建定时器在满 10s 单调时长后仍必须准时唤醒。
    clock::set_wall_skew_for_test(-7_200_000);
    tokio::time::advance(Duration::from_secs(5)).await;
    let notice = h.recv_wake().await?;
    wait_task_exit(&t1_ref).await?;
    assert!(notice.message.contains(&t1.id));
    clock::set_wall_skew_for_test(0);
    Ok(())
}

#[tokio::test]
async fn active_task_session_ids_tracks_running_timers_and_pending_wakes() -> Result<(), String> {
    let h = Harness::new();
    let allow_wake = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let allow_flag = Arc::clone(&allow_wake);
    let (attempt_tx, mut attempt_rx) = mpsc::unbounded_channel();
    h.mgr.set_wake_callback(Arc::new(move |n| {
        let ok = allow_flag.load(std::sync::atomic::Ordering::SeqCst);
        let _ = attempt_tx.send(n.session_id);
        Box::pin(async move {
            if ok {
                Ok(())
            } else {
                Err("会话正忙".into())
            }
        })
    }));

    // 1. 运行中的定时器使会话进入活跃豁免集合，取消后立即移出。
    let (t1, _, _) = h
        .schedule_timer("s1", "long", Duration::from_secs(600), "later")
        .await?;
    assert!(h.mgr.active_task_session_ids().await.contains("s1"));
    h.mgr.stop("s1", &t1.id).await.map_err(|e| e.to_string())?;
    assert!(!h.mgr.active_task_session_ids().await.contains("s1"));

    // 2. 定时器已到期但唤醒尚未确认送达（wake_pending）时仍保留在活跃集合内，避免唤醒前被休眠。
    let (_t2, t2_ref, _) = h
        .schedule_timer("s2", "short", Duration::from_millis(20), "wake")
        .await?;
    let seen_sid = tokio::time::timeout(Duration::from_secs(2), attempt_rx.recv())
        .await
        .map_err(|_| "等待首次唤醒尝试超时".to_owned())?
        .ok_or("唤醒通道提前关闭")?;
    assert_eq!(seen_sid, "s2");
    wait_task_exit(&t2_ref).await?;
    assert!(t2_ref.pending().is_some());
    assert!(h.mgr.active_task_session_ids().await.contains("s2"));

    // 3. 解除投递阻塞或归档清理后移出活跃集合。
    allow_wake.store(true, std::sync::atomic::Ordering::SeqCst);
    h.mgr.stop_for_session("s2").await;
    assert!(!h.mgr.active_task_session_ids().await.contains("s2"));
    h.mgr.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_returns_after_bounded_timeout_when_driver_is_stuck() -> Result<(), String> {
    let h = Harness::new();
    let _stuck_rx = h.mgr.subscribe_shutdown();
    tokio::time::timeout(
        SHUTDOWN_DRAIN_TIMEOUT + Duration::from_secs(1),
        h.mgr.shutdown(),
    )
    .await
    .map_err(|_| "bg_tasks.shutdown() 必须在有界超时内返回".to_owned())?;
    assert!(*h.mgr.stopping.borrow());
    assert!(!h.mgr.stopping.is_closed());
    Ok(())
}

#[path = "bg_tasks/archive_persist_tests.rs"]
mod archive_persist_tests;
