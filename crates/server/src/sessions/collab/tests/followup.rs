use super::*;
#[tokio::test]
async fn timer_keeps_dispatch_and_returns_only_followup() -> TestResult {
    let h = setup().await?;
    set_delegated(&h, mock_delegation_map(&["mock-a"])).await?;
    let (pid, cid) = create_parent_and_child(&h, "值守").await?;
    let bg = crate::workspace::BackgroundTaskManager::new(
        tokio::sync::broadcast::channel(32).0,
        h.data_dir.clone(),
    );
    h.manager.bind_background_tasks(&bg);
    let mut rx = h.manager.subscribe();
    h.manager
        .dispatch_collab_turn(&pid, &cid, Uuid::new_v4(), "[BLOCK]")
        .await?;
    wait_event(&mut rx, |e| {
        matches!(e.event, Event::ApprovalRequested { .. })
    })
    .await?;
    bg.schedule_timer_duration(
        &cid,
        None,
        std::time::Duration::from_millis(30),
        "复查结论".into(),
    )
    .await?;
    h.manager
        .respond_approval(&cid, "ap-1", mesh_protocol::ApprovalDecision::Allow, None)
        .await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    wait_turn_finished(&mut rx, &cid, None).await?;
    let result = h.manager.read_collab_turn(&pid, &cid, None, None).await?;
    assert_eq!(result.turn.round, 2);
    assert!(result.text.contains("复查结论"));
    let batch = h
        .manager
        .try_collab_continue_batch(&pid, |items| batch_prompt("wake", items))
        .await?;
    assert_eq!(batch.iter().map(|t| t.round).collect::<Vec<_>>(), [2]);
    wait_turn_finished(&mut rx, &pid, None).await?;
    bg.shutdown().await;
    Ok(())
}
