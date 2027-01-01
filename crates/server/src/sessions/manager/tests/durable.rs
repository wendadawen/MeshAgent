use super::*;
use crate::sessions::test_support::TestResult;
#[tokio::test]
async fn restart_holds_edited_queue_with_images_until_explicit_resume() -> TestResult {
    let mut h = harness().await?;
    let (sid, mut rx) = (
        h.create_session(ProviderKind::Mock, None, None, None)
            .await?
            .id,
        h.manager.subscribe(),
    );
    events::start_blocked(&h.manager, &mut rx, &sid, "block").await?;
    let image = mesh_protocol::ImageAttachment {
        name: "图.png".into(),
        mime_type: "image/png".into(),
        data_base64: "YQ==".into(),
    };
    let id = h
        .manager
        .send_message(&sid, "图片", vec![image.clone()], false)
        .await?
        .1
        .ok_or("未入队")?;
    h.manager.update_queued_message(&sid, &id, "保留").await?;
    h.manager
        .send_message(&sid, "继续", Vec::new(), false)
        .await?;
    let m = h.restart_manager().await;
    h.store.reset_busy_sessions(123).await?;
    let detail = m.get_session_detail(&sid, None).await?;
    assert!(detail.queue_held);
    assert_eq!(detail.queue[0].text, "保留");
    assert!(detail.queue[0].images[0].data_base64.is_empty());
    assert_eq!(m.cancel_queued_message(&sid, &id).await?.images, [image]);
    let m = h.restart_manager().await;
    h.store.reset_busy_sessions(456).await?;
    assert_eq!(
        m.get_session_detail(&sid, None).await?.queue[0].text,
        "继续"
    );
    assert_eq!(*h.log.lock().await, ["block"]);
    let mut rx = m.subscribe();
    m.resume_queue(&sid).await?;
    wait_event(&mut rx, |e| {
        matches!(e, Event::TurnFinished { ok: true, .. })
    })
    .await?;
    let m = h.restart_manager().await;
    h.store.reset_busy_sessions(789).await?;
    assert!(m.get_session_detail(&sid, None).await?.queue.is_empty());
    assert_eq!(*h.log.lock().await, ["block", "继续"]);
    Ok(())
}
