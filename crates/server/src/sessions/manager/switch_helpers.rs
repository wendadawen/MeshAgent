//! 会话切换辅助：跨压缩窗口历史扫描与厂商模型档案同步。

use std::collections::HashSet;
use std::sync::Arc;

use mesh_protocol::{Event, ModelPref, ProviderKind};

use crate::sessions::SessionError;
use crate::sessions::engine;
use crate::sessions::live::LiveSession;
use crate::sessions::manager::SessionManager;
use crate::sessions::records::ResolvedModel;

impl SessionManager {
    pub(in crate::sessions::manager) async fn has_successful_non_compact_turn_after(
        &self,
        session_id: &str,
        switch_seq: u64,
    ) -> Result<bool, SessionError> {
        const PAGE_SIZE: u32 = 64;
        let min_seq = switch_seq.saturating_add(1);
        let mut cursor = None;
        let mut compact_turns = HashSet::new();
        let mut pending_ok = HashSet::new();
        loop {
            let rows = self
                .engine
                .store
                .list_session_events_range_by_types_desc(
                    session_id,
                    Some(min_seq),
                    cursor,
                    &["turn_started", "turn_finished"],
                    PAGE_SIZE,
                )
                .await
                .map_err(engine::map_store)?;
            let exhausted = rows.len() < PAGE_SIZE as usize;
            let oldest_seq = rows.last().map(|env| env.seq);
            for env in rows {
                match env.event {
                    Event::TurnStarted { turn_id, kind } => {
                        if kind == mesh_protocol::TurnKind::Compact {
                            pending_ok.remove(&turn_id);
                            compact_turns.insert(turn_id);
                        } else if pending_ok.contains(&turn_id) {
                            return Ok(true);
                        }
                    }
                    Event::TurnFinished {
                        turn_id,
                        ok: true,
                        interrupted: false,
                        ..
                    } if !compact_turns.contains(&turn_id) => {
                        pending_ok.insert(turn_id);
                    }
                    _ => {}
                }
            }
            let Some(oldest) = oldest_seq else {
                break;
            };
            if exhausted || oldest <= min_seq {
                break;
            }
            cursor = Some(oldest.saturating_sub(1));
        }
        Ok(pending_ok.iter().any(|tid| !compact_turns.contains(tid)))
    }

    pub(super) async fn sync_existing_profile_model(
        &self,
        session_id: &str,
        provider: ProviderKind,
        resolved: &ResolvedModel,
    ) -> Result<Option<ModelPref>, SessionError> {
        let mut profiles = self
            .engine
            .store
            .get_agent_profiles(session_id)
            .await
            .map_err(engine::map_store)?;
        let Some(profile) = profiles.iter_mut().find(|p| p.provider == provider) else {
            return Ok(None);
        };
        profile.model.clone_from(&resolved.model);
        profile.effort.clone_from(&resolved.effort);
        profile.fast = resolved.fast;
        profile.thinking = resolved.thinking;
        profile.context_tier.clone_from(&resolved.context_tier);
        let pref = profile.to_model_pref();
        self.engine
            .store
            .save_agent_profiles(session_id, &profiles)
            .await
            .map_err(engine::map_store)?;
        Ok(Some(pref))
    }

    /// 落盘期间有新驱动装入时复核并同步模型；`window_reset` 且 `applied_auto_compact` 不一致，
    /// 或重试耗尽仍未同步时，主动摘除并收回驱动，绝不静默放行不一致活驱动。
    pub(super) async fn resync_driver_model_or_retire(
        &self,
        live: &Arc<LiveSession>,
        resolved: &ResolvedModel,
        window_reset: bool,
        next_auto_compact: &Option<String>,
    ) {
        const MAX_SYNC_RETRIES: usize = 4;
        let mut synced_gen = None;
        for _ in 0..=MAX_SYNC_RETRIES {
            let target = {
                let mut state = live.inner.lock().await;
                if state.session.archived
                    || state.driver.is_none()
                    || synced_gen == Some(state.driver_gen)
                {
                    return;
                }
                if window_reset && state.applied_auto_compact != *next_auto_compact {
                    let taken = state.take_driver();
                    drop(state);
                    live.retire_driver_and_settle_turn(
                        &self.engine,
                        taken,
                        true,
                        "模型落盘期间新装入驱动的自动压缩策略不一致，已收回驱动以重新拉起".into(),
                    )
                    .await;
                    return;
                }
                state.driver.clone().map(|d| (d, state.driver_gen))
            };
            let Some((driver, driver_gen)) = target else {
                return;
            };
            if let Err(err) = driver
                .set_model(
                    &resolved.model,
                    resolved.effort.as_deref(),
                    resolved.fast,
                    resolved.thinking,
                    resolved.context_tier.as_deref(),
                )
                .await
            {
                if live.inner.lock().await.driver_gen != driver_gen {
                    continue;
                }
                let taken = {
                    let mut state = live.inner.lock().await;
                    if state.driver_gen == driver_gen {
                        state.take_driver()
                    } else {
                        (None, None)
                    }
                };
                if taken.0.is_some() {
                    live.retire_driver_and_settle_turn(
                        &self.engine,
                        taken,
                        true,
                        format!("模型落盘期间新装入驱动同步失败，已收回驱动: {err}"),
                    )
                    .await;
                }
                return;
            }
            synced_gen = Some(driver_gen);
        }
        let taken = {
            let mut state = live.inner.lock().await;
            if state.session.archived
                || state.driver.is_none()
                || synced_gen == Some(state.driver_gen)
            {
                (None, None)
            } else {
                state.take_driver()
            }
        };
        if taken.0.is_some() {
            live.retire_driver_and_settle_turn(
                &self.engine,
                taken,
                true,
                "模型落盘期间驱动持续重建，未能同步新模型，已收回驱动".into(),
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::test_support::{TestHub, TestResult};
    use mesh_protocol::{ApprovalDecision, PermissionMode, SessionStatus};
    use mesh_providers::{DriverProcessStatus, DriverSession, ProviderError, TurnInput};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ModelDriver {
        hits: Arc<AtomicUsize>,
        live: Option<Arc<LiveSession>>,
    }

    #[async_trait::async_trait]
    impl DriverSession for ModelDriver {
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
            _: ApprovalDecision,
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
            self.hits.fetch_add(1, Ordering::SeqCst);
            if let Some(live) = &self.live
                && let Ok(mut st) = live.inner.try_lock()
            {
                st.driver_gen = st.driver_gen.saturating_add(1);
                return Err(ProviderError::Process("gen changed".into()));
            }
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

    fn resolved_a() -> ResolvedModel {
        ResolvedModel {
            model: "mock-a".into(),
            effort: None,
            fast: false,
            thinking: false,
            context_tier: None,
        }
    }

    #[tokio::test]
    async fn resync_model_retires_on_auto_compact_mismatch_and_retry_exhaustion() -> TestResult {
        let hub = TestHub::with_mock("model-resync").await?;
        let s = hub
            .create_session(ProviderKind::Mock, Some("mock-a"), None, None)
            .await?;
        let live = hub.manager.live_for(&s.id).await?;

        // 1. window_reset 且 applied_auto_compact 不一致时直接收回驱动，不热调 set_model。
        let hits = Arc::new(AtomicUsize::new(0));
        {
            let mut st = live.inner.lock().await;
            st.driver = Some(Arc::new(ModelDriver {
                hits: Arc::clone(&hits),
                live: None,
            }));
            st.applied_auto_compact = Some("old-compact".into());
            st.session.process_alive = true;
            st.session.status = SessionStatus::Idle;
        }
        hub.manager
            .resync_driver_model_or_retire(&live, &resolved_a(), true, &Some("new-compact".into()))
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(live.inner.lock().await.driver.is_none());

        // 2. 重试耗尽仍未同步时收回活跃驱动并收尾回合。
        let churn_hits = Arc::new(AtomicUsize::new(0));
        {
            let mut st = live.inner.lock().await;
            st.driver = Some(Arc::new(ModelDriver {
                hits: Arc::clone(&churn_hits),
                live: Some(Arc::clone(&live)),
            }));
            st.applied_auto_compact = None;
            st.session.process_alive = true;
            st.session.status = SessionStatus::Running;
            st.begin_test_turn("t-model-exhaust");
        }
        hub.manager
            .resync_driver_model_or_retire(&live, &resolved_a(), false, &None)
            .await;
        assert_eq!(churn_hits.load(Ordering::SeqCst), 5);
        {
            let st = live.inner.lock().await;
            assert!(st.driver.is_none());
            assert!(st.current_turn.is_none());
            assert_eq!(st.session.status, SessionStatus::Error);
        }
        hub.manager.shutdown_all().await;
        Ok(())
    }
}
