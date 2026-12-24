//! 会话中途切换 Agent 与同厂商模型切换：跨厂商保留各自原生线程与挂起异步提问，同厂商复用 `set_model`。

use std::sync::Arc;

use mesh_protocol::{Event, ModelPref, ModelSelection, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, now_ms};
use crate::sessions::live::{LiveSession, is_busy};
use crate::sessions::manager::SessionManager;
use crate::sessions::pump_decisions::compute_pending_summary;
use crate::sessions::records::{ResolvedModel, resolve_provider_model};
use crate::storage::AgentProfile;

/// 会话中途切换 Agent 的入参。
pub struct SwitchAgentParams {
    pub session_id: String,
    pub provider: ProviderKind,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: bool,
    pub thinking: bool,
    pub context_tier: Option<String>,
}

impl SessionManager {
    /// 同会话直接切换执行 Agent 或模型（仅空闲/出错态允许），各自保留并自动恢复对应原生线程。
    pub async fn switch_session_agent(
        &self,
        params: SwitchAgentParams,
    ) -> Result<Session, SessionError> {
        let live = self.live_for(&params.session_id).await?;
        // 预热目标厂商探测缓存，避免首次冷探测持有会话 `action` 锁阻塞其余交互。
        let _ = self.engine.providers.probe_one(params.provider).await;
        let _action = live.action.lock().await;
        let prev = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            if is_busy(state.session.status) || !state.queue.is_empty() {
                return Err(SessionError::Busy);
            }
            state.session.clone()
        };

        let mut profiles = self
            .engine
            .store
            .get_agent_profiles(&prev.id)
            .await
            .map_err(engine::map_store)?;
        let saved = profiles
            .iter()
            .find(|profile| profile.provider == params.provider);
        let default_profile = saved.filter(|_| params.model.is_none());
        let ResolvedModel {
            model,
            effort,
            fast,
            thinking,
            context_tier,
        } = resolve_provider_model(
            &self.engine.providers,
            params.provider,
            ModelSelection {
                model: params
                    .model
                    .or_else(|| default_profile.map(|profile| profile.model.clone())),
                effort: params
                    .effort
                    .or_else(|| default_profile.and_then(|profile| profile.effort.clone())),
                fast: default_profile.map_or(params.fast, |profile| profile.fast),
                thinking: default_profile.map_or(params.thinking, |profile| profile.thinking),
                context_tier: params
                    .context_tier
                    .or_else(|| default_profile.and_then(|profile| profile.context_tier.clone())),
            },
        )
        .await?;

        if prev.provider == params.provider
            && prev.model == model
            && prev.effort == effort
            && prev.fast == fast
            && prev.thinking == thinking
            && prev.context_tier == context_tier
        {
            return Ok(self.engine.enrich(prev).await);
        }

        if prev.provider == params.provider {
            return self
                .apply_model_locked(
                    &live,
                    ResolvedModel {
                        model,
                        effort,
                        fast,
                        thinking,
                        context_tier,
                    },
                )
                .await;
        }

        let (target_external_id, target_last_seq) = saved.map_or((None, 0), |profile| {
            (profile.external_id.clone(), profile.last_seq)
        });
        let resumed = target_external_id.is_some();

        let outgoing_last_seq = self
            .engine
            .store
            .latest_seq()
            .await
            .map_err(engine::map_store)?;
        profiles.retain(|p| p.provider != prev.provider && p.provider != params.provider);
        profiles.push(AgentProfile {
            provider: prev.provider,
            model: prev.model.clone(),
            effort: prev.effort.clone(),
            fast: prev.fast,
            thinking: prev.thinking,
            context_tier: prev.context_tier.clone(),
            external_id: prev.external_id.clone(),
            last_seq: outgoing_last_seq,
        });
        profiles.push(AgentProfile {
            provider: params.provider,
            model: model.clone(),
            effort: effort.clone(),
            fast,
            thinking,
            context_tier: context_tier.clone(),
            external_id: target_external_id.clone(),
            last_seq: target_last_seq,
        });

        let mut updated = prev.clone();
        updated.provider = params.provider;
        updated.model = model.clone();
        updated.effort = effort;
        updated.fast = fast;
        updated.thinking = thinking;
        updated.context_tier = context_tier;
        updated.external_id = target_external_id;
        updated.agent_models = profiles
            .iter()
            .map(|profile| (profile.provider, profile.to_model_pref()))
            .collect();
        updated.context_used = None;
        updated.context_limit = 0;
        updated.status = SessionStatus::Idle;
        updated.process_alive = false;
        updated.updated_at = now_ms();

        // 旧驱动立即分离并在后台异步退出，切换结果和注记在同一事务里落盘。
        let _ = live.detach_driver_async().await;
        let mut gate = live.persist_gate.lock().await;
        self.engine.enrich_session(&mut updated).await;
        let _publish = self.engine.publish_lock.lock().await;
        let mut state = live.inner.lock().await;
        // 切换准备期间允许标记已读；同时基于当前内存待决提问同步 pending_summary，保留异步 deferred 提问。
        updated.unread = state.session.unread;
        updated.pending_summary = compute_pending_summary(&state.pending, &state.pending_questions);
        let events = self
            .engine
            .store
            .save_session_switch_events(
                &updated,
                &profiles,
                vec![
                    Event::SessionUpdated {
                        session: Box::new(updated.clone()),
                    },
                    Event::AgentSwitched {
                        to_provider: params.provider,
                        to_model: model,
                        resumed: Some(resumed),
                    },
                ],
            )
            .await
            .map_err(engine::map_store)?;
        state.session = updated.clone();
        *gate = state.advance_rev();
        drop(state);
        for envelope in events {
            let _ = self.engine.events.send(envelope);
        }
        Ok(updated)
    }

    /// 同厂商切模型/参数的唯一提交入口（调用方已持有 `live.action`）：
    /// 保留 `external_id` 与热驱动（仅自动压缩阈值变化且空闲可卸载时热拆），不写伪 `AgentSwitched`、
    /// 不新增未切换过的 `agent_models` 条目、不推进 `last_seq`；若已有该厂商档案则同步刷新其模型偏好。
    pub(in crate::sessions) async fn apply_model_locked(
        &self,
        live: &Arc<LiveSession>,
        resolved: ResolvedModel,
    ) -> Result<Session, SessionError> {
        let (current, driver, applied_auto_compact, can_detach) = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            (
                state.session.clone(),
                state.driver.clone(),
                state.applied_auto_compact.clone(),
                state.can_detach_driver(),
            )
        };
        let model_changed = current.model != resolved.model;
        let tier_changed = current.context_tier != resolved.context_tier;
        let window_reset = model_changed || tier_changed;
        let next_auto_compact = self
            .engine
            .resolved_auto_compact_for(
                current.provider,
                if window_reset {
                    0
                } else {
                    current.context_limit
                },
            )
            .await;
        let detach_for_auto_compact = window_reset
            && can_detach
            && driver.is_some()
            && applied_auto_compact != next_auto_compact;
        if !detach_for_auto_compact && let Some(driver) = driver {
            driver
                .set_model(
                    &resolved.model,
                    resolved.effort.as_deref(),
                    resolved.fast,
                    resolved.thinking,
                    resolved.context_tier.as_deref(),
                )
                .await
                .map_err(|err| SessionError::Provider(err.to_string()))?;
        }
        let mut profiles = self
            .engine
            .store
            .get_agent_profiles(&current.id)
            .await
            .map_err(engine::map_store)?;
        let synced_pref =
            if let Some(profile) = profiles.iter_mut().find(|p| p.provider == current.provider) {
                profile.model.clone_from(&resolved.model);
                profile.effort.clone_from(&resolved.effort);
                profile.fast = resolved.fast;
                profile.thinking = resolved.thinking;
                profile.context_tier.clone_from(&resolved.context_tier);
                let pref = profile.to_model_pref();
                self.engine
                    .store
                    .save_agent_profiles(&current.id, &profiles)
                    .await
                    .map_err(engine::map_store)?;
                Some(pref)
            } else {
                None
            };
        let (rev, updated) = {
            let mut state = live.inner.lock().await;
            state.session.model = resolved.model;
            state.session.effort = resolved.effort;
            state.session.fast = resolved.fast;
            state.session.thinking = resolved.thinking;
            state.session.context_tier = resolved.context_tier;
            if let Some(pref) = synced_pref {
                state.session.agent_models.insert(current.provider, pref);
            } else if state.session.agent_models.contains_key(&current.provider) {
                let next_pref = ModelPref {
                    model: state.session.model.clone(),
                    effort: state.session.effort.clone(),
                    fast: state.session.fast,
                    thinking: state.session.thinking,
                    context_tier: state.session.context_tier.clone(),
                };
                state
                    .session
                    .agent_models
                    .insert(current.provider, next_pref);
            }
            if window_reset {
                state.session.context_limit = 0;
                if let Some(turn) = state.current_turn.as_mut() {
                    turn.reset_context_on_finish = true;
                }
            }
            state.session.updated_at = now_ms();
            state.snapshot()
        };
        if detach_for_auto_compact {
            live.detach_if_idle_locked(&self.engine, None).await;
        }
        live.persist_snapshot(&self.engine, rev, &updated, None)
            .await?;
        let session = live.inner.lock().await.session.clone();
        Ok(self.engine.enrich(session).await)
    }
}
