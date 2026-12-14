//! 持久化历史已满时，刚完成的长命令仍应可查，重启不重跑。

use std::io::Write;
use std::sync::Arc;

use mesh_protocol::BgTaskStatus;
use mesh_server::workspace::BackgroundTaskManager;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

use crate::common::{EVENT_TIMEOUT, TempDir};

#[tokio::test]
async fn long_running_command_finishing_after_history_cap_keeps_output_and_never_reruns()
-> Result<(), Box<dyn std::error::Error>> {
    let data = TempDir::create()?;
    let work = TempDir::create()?;
    let gate = work.path().join("release.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&gate)
            .status()?
            .success()
    );
    // 双向打开，测试侧不阻塞等待子进程打开读端。用一个字节显式放行，完成由唤醒事件确认。
    let mut release = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(gate)?;
    let (tx, _) = broadcast::channel(32);
    let manager = BackgroundTaskManager::new(tx.clone(), data.path().into());
    let (wake_tx, mut wakes) = mpsc::unbounded_channel();
    let wake_tx2 = wake_tx.clone();
    manager.set_wake_callback(Arc::new(move |notice| {
        let _ = wake_tx.send(notice);
        Box::pin(async { Ok(()) })
    }));
    let long = manager
        .spawn_command(
            "s1",
            work.path().into(),
            None,
            "read signal < release.fifo && echo long_cmd_final_output && echo run >> runs.txt"
                .into(),
            true,
        )
        .await?;
    for i in 0..20 {
        let timer = manager
            .schedule_timer("s1", None, 600, format!("短任务 {i}"))
            .await?;
        manager.stop("s1", &timer.id).await?;
    }
    release.write_all(b"go\n")?;
    let notice = timeout(EVENT_TIMEOUT, wakes.recv())
        .await?
        .ok_or("任务唤醒通道关闭")?;
    assert!(notice.message.contains(&long.id) && notice.message.contains("long_cmd_final_output"));
    // 模拟真实优雅停机：等待唤醒确认后的快照清除落盘，再拉起新实例验证不会二次唤醒。
    manager.shutdown().await;
    let reopened = BackgroundTaskManager::new(tx, data.path().into());
    reopened.set_wake_callback(Arc::new(move |notice| {
        let _ = wake_tx2.send(notice);
        Box::pin(async { Ok(()) })
    }));
    reopened.restore(&["s1".into()]).await;
    for mgr in [manager, reopened] {
        let tasks = mgr.list("s1").await;
        assert_eq!(tasks.len(), 20);
        assert!(
            tasks
                .iter()
                .any(|t| t.id == long.id && t.status == BgTaskStatus::Completed)
        );
        assert!(
            mgr.read_log("s1", &long.id, 4096)
                .await?
                .0
                .contains("long_cmd_final_output")
        );
    }
    assert!(wakes.try_recv().is_err());
    assert_eq!(
        std::fs::read_to_string(work.path().join("runs.txt"))?,
        "run\n"
    );
    Ok(())
}
