use super::*;
use tokio::sync::mpsc;

#[tokio::test]
async fn bg_command_captures_output_and_triggers_wake_notice() -> Result<(), String> {
    let (tx, _rx) = broadcast::channel(16);
    let mgr = BackgroundTaskManager::new(tx, std::env::temp_dir());
    let (wake_tx, mut wake_rx) = mpsc::unbounded_channel();
    mgr.set_wake_callback(Arc::new(move |n| {
        let _ = wake_tx.send(n);
    }));

    let info = mgr
        .spawn_command(
            "s1",
            std::env::temp_dir(),
            Some("打印测试".into()),
            "echo hello_mesh_bg".into(),
            true,
        )
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(info.status, BgTaskStatus::Running);

    let notice = tokio::time::timeout(Duration::from_secs(3), wake_rx.recv())
        .await
        .map_err(|_| "等待后台任务唤醒超时".to_owned())?
        .ok_or_else(|| "唤醒通道关闭".to_owned())?;
    assert_eq!(notice.session_id, "s1");
    assert!(notice.message.contains("打印测试"));
    assert!(notice.message.contains("hello_mesh_bg"));

    let (log, _) = mgr
        .read_log("s1", &info.id, 4096)
        .await
        .map_err(|e| e.to_string())?;
    assert!(log.contains("hello_mesh_bg"));
    Ok(())
}

#[tokio::test]
async fn bg_timer_fires_and_cancel_suppresses_wakeup() -> Result<(), String> {
    let (tx, _rx) = broadcast::channel(16);
    let mgr = BackgroundTaskManager::new(tx, std::env::temp_dir());
    let (wake_tx, mut wake_rx) = mpsc::unbounded_channel();
    mgr.set_wake_callback(Arc::new(move |n| {
        let _ = wake_tx.send(n);
    }));

    let t1 = mgr
        .schedule_timer_duration(
            "s1",
            Some("短定时器".into()),
            Duration::from_millis(40),
            "检查构建结果".into(),
        )
        .await
        .map_err(|e| e.to_string())?;
    let t2 = mgr
        .schedule_timer_duration(
            "s1",
            Some("取消定时器".into()),
            Duration::from_millis(120),
            "不应触发".into(),
        )
        .await
        .map_err(|e| e.to_string())?;
    mgr.stop("s1", &t2.id).await.map_err(|e| e.to_string())?;

    let notice = tokio::time::timeout(Duration::from_secs(2), wake_rx.recv())
        .await
        .map_err(|_| "定时唤醒超时".to_owned())?
        .ok_or_else(|| "唤醒通道关闭".to_owned())?;
    assert!(notice.message.contains(&t1.id));
    assert!(notice.message.contains("检查构建结果"));

    let extra = tokio::time::timeout(Duration::from_millis(200), wake_rx.recv()).await;
    assert!(extra.is_err(), "已取消的定时器不应再次唤醒");
    Ok(())
}
