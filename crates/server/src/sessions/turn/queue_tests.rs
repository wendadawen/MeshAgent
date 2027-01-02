use super::*;
use crate::sessions::test_support::{TestHub, TestResult};
use mesh_protocol::{ProviderKind, QuestionRequest};

#[tokio::test]
async fn agy_deferred_rejects_queued_image_and_empty_answer_never_resolves() -> TestResult {
    let hub = TestHub::with_mock("q-r2").await?;
    let s = hub
        .create_session(ProviderKind::Mock, None, None, None)
        .await?;
    let live = hub.manager.live_for(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.session.provider = ProviderKind::Agy;
        st.pending_questions.push(QuestionRequest {
            id: "q-def".into(),
            session_id: s.id.clone(),
            items: Vec::new(),
            deferred: true,
            awaiting_parent: false,
            created_at: 1,
        });
    }
    let next = QueuedMessage {
        id: "m1".into(),
        text: "附带图片".into(),
        images: vec![ImageAttachment {
            name: "a.png".into(),
            mime_type: "image/png".into(),
            data_base64: "YQ==".into(),
        }],
        send_key: None,
    };
    assert!(matches!(
        launch_next(&hub.manager.engine, &live, next, true).await,
        Err(LaunchError::BeforeCommit(SessionError::InvalidInput(_)))
    ));
    resolve_deferred_question(
        &hub.manager.engine,
        &live,
        "   ",
        DecisionActor::Human,
        "q-def",
    )
    .await?;
    assert_eq!(live.inner.lock().await.pending_questions.len(), 1);
    hub.manager.shutdown_all().await;
    Ok(())
}

#[tokio::test]
async fn steer_preserves_deferred_when_flagged_distinguishes_persist_err_and_keeps_pause()
-> TestResult {
    use mesh_protocol::PermissionMode;
    use mesh_providers::{DriverProcessStatus, DriverSession};
    struct OkSteerDriver;
    #[async_trait::async_trait]
    impl DriverSession for OkSteerDriver {
        async fn warm_up(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn send_turn(&self, _: TurnInput) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn steer(&self, _: &TurnInput) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn compact(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: mesh_protocol::ApprovalDecision,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn respond_question(
            &self,
            _: &str,
            _: &[mesh_protocol::QuestionAnswer],
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn set_model(
            &self,
            _: &str,
            _: Option<&str>,
            _: bool,
            _: bool,
            _: Option<&str>,
        ) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn set_permission(&self, _: PermissionMode) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn process_status(&self) -> DriverProcessStatus {
            DriverProcessStatus {
                alive: true,
                pid: None,
            }
        }
        async fn stop(&self) -> Result<(), ProviderError> {
            Ok(())
        }
    }
    let hub = TestHub::with_mock("steer-r4").await?;
    let s = hub
        .create_session(ProviderKind::Mock, None, None, None)
        .await?;
    let live = hub.manager.live_for(&s.id).await?;
    {
        let mut st = live.inner.lock().await;
        st.begin_test_turn("t-s");
        st.session.status = SessionStatus::Running;
        st.driver = Some(Arc::new(OkSteerDriver));
        st.pending_questions.push(QuestionRequest {
            id: "q-keep".into(),
            session_id: s.id.clone(),
            items: Vec::new(),
            deferred: true,
            awaiting_parent: false,
            created_at: 1,
        });
    }
    assert!(matches!(
        try_steer(
            &hub.manager.engine,
            &live,
            "纠偏说明",
            &[],
            None,
            DeferredSteer::Ignore
        )
        .await?,
        SteerOutcome::Steered
    ));
    assert_eq!(live.inner.lock().await.pending_questions.len(), 1);
    hub.store.set_auto_continue_paused(&s.id, true).await?;
    hub.store.set_fail_append_event_for_test(true);
    assert!(matches!(
        try_steer(
            &hub.manager.engine,
            &live,
            "二次插话",
            &[],
            None,
            DeferredSteer::Ignore
        )
        .await?,
        SteerOutcome::SteeredPersistFailed(_)
    ));
    hub.store.set_fail_append_event_for_test(false);
    // 触发 save_session_events_and_resume 真实落盘失败：队列未入队且暂停标记未被误解除。
    live.inner.lock().await.session.context_used = Some(u64::MAX);
    assert!(
        enqueue_with_resume(
            &hub.manager.engine,
            &live,
            "回答".into(),
            Vec::new(),
            true,
            Some("q-keep")
        )
        .await
        .is_err()
    );
    assert!(hub.store.is_auto_continue_paused(&s.id).await?);
    assert!(live.inner.lock().await.queue.is_empty());
    live.inner.lock().await.session.context_used = None;
    hub.manager.shutdown_all().await;
    Ok(())
}
