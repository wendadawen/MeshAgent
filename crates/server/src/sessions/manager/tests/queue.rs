//! 会话出队优先级与打断搁置回归：用户输入优先于系统续跑，打断后用户排队保持且独立提醒存活。

use mesh_protocol::TurnKind;

use super::extra::mock_params;
use super::*;

#[tokio::test]
async fn user_queue_drains_before_system_queue() -> Result<(), String> {
    let Harness {
        manager, log, dir, ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            Some(dir.to_string_lossy().into_owned()),
            None,
            None,
        ))
        .await
        .map_err(|err| err.to_string())?;

    // 场景 1：常规轮次阻塞期间同时积压系统提醒与用户排队，结束后先清完用户排队再跑系统提醒。
    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;

    assert!(
        manager
            .send_system_message(&session.id, "sys-1".into())
            .await
            .map_err(|err| err.to_string())?
    );
    let (queued, _) = manager
        .send_message(&session.id, "user-1", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    assert!(
        manager
            .send_system_message(&session.id, "sys-2".into())
            .await
            .map_err(|err| err.to_string())?
    );
    let (queued, _) = manager
        .send_message(&session.id, "user-2", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);

    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(
        detail
            .queue
            .iter()
            .map(|q| q.text.as_str())
            .collect::<Vec<_>>(),
        ["user-1", "user-2"]
    );

    manager
        .respond_approval(&session.id, "ap-1", ApprovalDecision::Allow)
        .await
        .map_err(|err| err.to_string())?;

    let mut kinds = Vec::new();
    let mut finished = 0;
    wait_event(&mut rx, |event| {
        if let Event::TurnStarted { kind, .. } = event {
            kinds.push(*kind);
        }
        if matches!(event, Event::TurnFinished { ok: true, .. }) {
            finished += 1;
        }
        finished == 5
    })
    .await?;
    assert_eq!(
        log.lock().await.clone(),
        vec!["block", "user-1", "user-2", "sys-1", "sys-2"]
    );
    assert_eq!(
        kinds,
        vec![
            TurnKind::Chat,
            TurnKind::Chat,
            TurnKind::System,
            TurnKind::System
        ]
    );

    // 场景 2：系统轮次运行期间又有用户排队和新的系统提醒，结束后同样先执行用户输入。
    assert!(
        !manager
            .send_system_message(&session.id, "block".into())
            .await
            .map_err(|err| err.to_string())?
    );
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;
    assert!(
        manager
            .send_system_message(&session.id, "sys-after".into())
            .await
            .map_err(|err| err.to_string())?
    );
    let (queued, _) = manager
        .send_message(&session.id, "user-urgent", Vec::new(), true)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);

    manager
        .respond_approval(&session.id, "ap-1", ApprovalDecision::Allow)
        .await
        .map_err(|err| err.to_string())?;

    kinds.clear();
    finished = 0;
    wait_event(&mut rx, |event| {
        if let Event::TurnStarted { kind, .. } = event {
            kinds.push(*kind);
        }
        if matches!(event, Event::TurnFinished { ok: true, .. }) {
            finished += 1;
        }
        finished == 3
    })
    .await?;
    assert_eq!(
        log.lock().await.clone(),
        vec![
            "block",
            "user-1",
            "user-2",
            "sys-1",
            "sys-2",
            "block",
            "user-urgent",
            "sys-after",
        ]
    );
    assert_eq!(kinds, vec![TurnKind::Chat, TurnKind::System]);

    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(detail.queue.is_empty());
    assert_eq!(detail.session.status, SessionStatus::Idle);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

#[tokio::test]
async fn interrupt_keeps_user_queue_held_while_system_reminders_survive() -> Result<(), String> {
    let Harness {
        manager,
        log,
        interrupts,
        dir,
        ..
    } = harness().await?;
    let mut rx = manager.subscribe();
    let session = manager
        .create_session(mock_params(
            Some(dir.to_string_lossy().into_owned()),
            None,
            None,
        ))
        .await
        .map_err(|err| err.to_string())?;

    manager
        .send_message(&session.id, "block", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |e| matches!(e, Event::ApprovalRequested { .. })).await?;

    let (queued, held_id) = manager
        .send_message(&session.id, "user-held", Vec::new(), false)
        .await
        .map_err(|err| err.to_string())?;
    assert!(queued);
    let held_id = held_id.ok_or("缺少排队 ID")?;
    assert!(
        manager
            .send_system_message(&session.id, "timer-queued".into())
            .await
            .map_err(|err| err.to_string())?
    );

    manager
        .interrupt_session(&session.id)
        .await
        .map_err(|err| err.to_string())?;

    let mut started_kinds = Vec::new();
    let mut saw_interrupt = false;
    let mut saw_system_done = false;
    wait_event(&mut rx, |event| {
        if let Event::TurnStarted { kind, .. } = event {
            started_kinds.push(*kind);
        }
        if matches!(
            event,
            Event::TurnFinished {
                ok: false,
                interrupted: true,
                ..
            }
        ) {
            saw_interrupt = true;
        }
        if saw_interrupt && matches!(event, Event::TurnFinished { ok: true, .. }) {
            saw_system_done = true;
        }
        saw_interrupt && saw_system_done
    })
    .await?;

    assert_eq!(interrupts.load(Ordering::SeqCst), 1);
    assert_eq!(started_kinds, vec![TurnKind::System]);
    assert_eq!(log.lock().await.clone(), vec!["block", "timer-queued"]);
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert_eq!(
        detail
            .queue
            .iter()
            .map(|q| q.text.as_str())
            .collect::<Vec<_>>(),
        ["user-held"]
    );

    // 打断空闲后又到达新的独立定时器/命令提醒：仍应执行，且不能顺带拉起被搁置的用户排队。
    started_kinds.clear();
    assert!(
        !manager
            .send_system_message(&session.id, "timer-after-stop".into())
            .await
            .map_err(|err| err.to_string())?
    );
    wait_event(&mut rx, |event| {
        if let Event::TurnStarted { kind, .. } = event {
            started_kinds.push(*kind);
        }
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(started_kinds, vec![TurnKind::System]);
    assert_eq!(
        log.lock().await.clone(),
        vec!["block", "timer-queued", "timer-after-stop"]
    );
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(detail.session.status, SessionStatus::Idle);
    assert_eq!(
        detail
            .queue
            .iter()
            .map(|q| q.text.as_str())
            .collect::<Vec<_>>(),
        ["user-held"]
    );

    // 用户手动立即发送被搁置的排队消息后，应以普通对话轮次正常执行并清空队列。
    started_kinds.clear();
    manager
        .promote_queued_message(&session.id, &held_id)
        .await
        .map_err(|err| err.to_string())?;
    wait_event(&mut rx, |event| {
        if let Event::TurnStarted { kind, .. } = event {
            started_kinds.push(*kind);
        }
        matches!(event, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    assert_eq!(started_kinds, vec![TurnKind::Chat]);
    assert_eq!(
        log.lock().await.clone(),
        vec!["block", "timer-queued", "timer-after-stop", "user-held"]
    );
    let detail = manager
        .get_session_detail(&session.id, None, None)
        .await
        .map_err(|err| err.to_string())?;
    assert!(detail.queue.is_empty());
    assert_eq!(detail.session.status, SessionStatus::Idle);
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}
