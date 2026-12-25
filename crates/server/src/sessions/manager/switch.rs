//! 会话中途切换 Agent 与同厂商模型切换：跨厂商保留各自原生线程与挂起异步提问，同厂商复用 `set_model`。

use std::sync::Arc;

use mesh_protocol::{Event, ModelPref, ModelSelection, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine;
use crate::sessions::live::{LiveSession, is_busy, spawn_stop_driver, stop_driver};
use crate::sessions::manager::SessionManager;
use crate::sessions::pump::compute_pending_summary;
use crate::sessions::records::{ResolvedModel, resolve_provider_model};
use crate::storage::AgentProfile;
use crate::util::now_ms;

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
        let explicit_model = params
            .model
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let explicit_effort = params
            .effort
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let explicit_tier = params
            .context_tier
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());
        let default_profile = saved.filter(|_| explicit_model.is_none());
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
                model: explicit_model
                    .or_else(|| default_profile.map(|profile| profile.model.clone())),
                effort: explicit_effort
                    .or_else(|| default_profile.and_then(|profile| profile.effort.clone())),
                fast: default_profile.map_or(params.fast, |profile| profile.fast),
                thinking: default_profile.map_or(params.thinking, |profile| profile.thinking),
                context_tier: explicit_tier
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

        // 仅当 prev 为初始厂商，或最近一次切入后实际完成过回合（含不写 UserMessage 的 hidden_system），
        // 才推进 outgoing_last_seq；避免连续空切（如 B -> A -> B 未在 A 发言）误推进交接游标。
        let prev_saved_seq = profiles
            .iter()
            .find(|p| p.provider == prev.provider)
            .map_or(0, |p| p.last_seq);
        let last_switch_seq = self
            .engine
            .store
            .list_session_events_range_by_types_desc(&prev.id, None, None, &["agent_switched"], 1)
            .await
            .map_err(engine::map_store)?
            .first()
            .map(|env| env.seq);
        let should_advance_outgoing = match last_switch_seq {
            None => true,
            Some(switch_seq) if prev_saved_seq > switch_seq => true,
            Some(switch_seq) => !self
                .engine
                .store
                .list_session_events_range_by_types_desc(
                    &prev.id,
                    Some(switch_seq.saturating_add(1)),
                    None,
                    &["turn_finished"],
                    1,
                )
                .await
                .map_err(engine::map_store)?
                .is_empty(),
        };
        let outgoing_last_seq = if should_advance_outgoing {
            self.engine
                .store
                .latest_seq()
                .await
                .map_err(engine::map_store)?
        } else {
            prev_saved_seq
        };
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

        // 不持 `live.inner` 跨 SQLite `await`，事务落盘成功后再更新内存并分离旧驱动，避免失败丢驱或阻塞读。
        let mut gate = live.persist_gate.lock().await;
        self.engine.enrich_session(&mut updated).await;
        {
            let state = live.inner.lock().await;
            updated.unread = state.session.unread;
            updated.pending_summary =
                compute_pending_summary(&state.pending, &state.pending_questions);
        }
        let (taken_driver, unread_followup) = {
            let _publish = self.engine.publish_lock.lock().await;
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
            let (driver, followup) = {
                let mut state = live.inner.lock().await;
                let (driver, _) = state.take_driver();
                let unread_cleared = updated.unread && !state.session.unread;
                state.session = updated.clone();
                if unread_cleared {
                    state.session.unread = false;
                    updated.unread = false;
                }
                *gate = state.advance_rev();
                let followup = unread_cleared.then(|| state.snapshot());
                (driver, followup)
            };
            for envelope in events {
                let _ = self.engine.events.send(envelope);
            }
            (driver, followup)
        };
        drop(gate);
        if let Some(driver) = taken_driver {
            spawn_stop_driver(driver);
        }
        if let Some((rev, snap)) = unread_followup
            && let Err(err) = live.persist_snapshot(&self.engine, rev, &snap, None).await
        {
            tracing::warn!(session_id = %snap.id, "同步切换期间已读状态失败: {err}");
        }
        Ok(updated)
    }

    /// 同厂商切模型/参数的唯一提交入口（调用方已持有 `live.action`）：
    /// 保留 `external_id` 与热驱动（仅自动压缩阈值变化且空闲可卸载时合并摘驱），不写伪 `AgentSwitched`、
    /// 不新增未切换过的 `agent_models` 条目、不推进 `last_seq`；若已有该厂商档案则同步刷新其模型偏好。
    pub(in crate::sessions) async fn apply_model_locked(
        &self,
        live: &Arc<LiveSession>,
        resolved: ResolvedModel,
    ) -> Result<Session, SessionError> {
        const MAX_SYNC_RETRIES: usize = 4;
        let (session_id, provider, window_reset, limit_for_policy) = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            let window_reset = state.session.model != resolved.model
                || state.session.context_tier != resolved.context_tier;
            let limit = if window_reset {
                0
            } else {
                state.session.context_limit
            };
            (
                state.session.id.clone(),
                state.session.provider,
                window_reset,
                limit,
            )
        };
        let next_auto_compact = self
            .engine
            .resolved_auto_compact_for(provider, limit_for_policy)
            .await;

        let mut synced_gen: Option<u64> = None;
        let mut committed = None;
        for _ in 0..=MAX_SYNC_RETRIES {
            let sync_target = {
                let mut state = live.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                let detach_for_auto_compact = window_reset
                    && state.can_detach_driver()
                    && state.driver.is_some()
                    && state.applied_auto_compact != next_auto_compact;
                if !detach_for_auto_compact
                    && synced_gen != Some(state.driver_gen)
                    && let Some(driver) = state.driver.clone()
                {
                    Some((driver, state.driver_gen))
                } else {
                    let taken_driver = if detach_for_auto_compact {
                        state.take_driver().0
                    } else {
                        None
                    };
                    state.session.model.clone_from(&resolved.model);
                    state.session.effort.clone_from(&resolved.effort);
                    state.session.fast = resolved.fast;
                    state.session.thinking = resolved.thinking;
                    state
                        .session
                        .context_tier
                        .clone_from(&resolved.context_tier);
                    if let Some(pref) = state.session.agent_models.get_mut(&provider) {
                        pref.model.clone_from(&resolved.model);
                        pref.effort.clone_from(&resolved.effort);
                        pref.fast = resolved.fast;
                        pref.thinking = resolved.thinking;
                        pref.context_tier.clone_from(&resolved.context_tier);
                    }
                    if window_reset {
                        state.session.context_limit = 0;
                    }
                    let next_label = state
                        .current_turn
                        .as_ref()
                        .is_some_and(|turn| turn.cold_launching)
                        .then(|| engine::format_model_label(&state.session));
                    if let Some(turn) = state.current_turn.as_mut() {
                        if let Some(label) = next_label {
                            // 冷启未投递前切换模型：刷新本轮模型标签，且绝不误置 reset_context_on_finish。
                            turn.model_label = label;
                        } else if window_reset {
                            turn.reset_context_on_finish = true;
                        }
                    }
                    state.session.updated_at = now_ms();
                    let (rev, updated) = state.snapshot();
                    committed = Some((rev, updated, taken_driver));
                    None
                }
            };
            let Some((driver, generation)) = sync_target else {
                break;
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
                if live.inner.lock().await.driver_gen != generation {
                    continue;
                }
                return Err(SessionError::Provider(err.to_string()));
            }
            synced_gen = Some(generation);
        }
        let Some((mut rev, mut updated, taken_driver)) = committed else {
            return Err(SessionError::Provider("驱动持续重建，未能同步模型".into()));
        };
        let had_taken_driver = taken_driver.is_some();
        if let Some(driver) = taken_driver {
            stop_driver(driver).await;
        }
        // 仅在驱动同步与内存变更确认提交后再更新 agent_profiles，避免同步失败后双表分叉；
        // 若写档案失败且已摘除旧驱动，仍须补发离线快照，防止前端残留假在线状态。
        match self
            .sync_existing_profile_model(&session_id, provider, &resolved)
            .await
        {
            Ok(Some(pref)) if updated.agent_models.get(&provider) != Some(&pref) => {
                let mut state = live.inner.lock().await;
                state.session.agent_models.insert(provider, pref);
                (rev, updated) = state.snapshot();
            }
            Ok(_) => {}
            Err(err) => {
                if had_taken_driver {
                    tracing::warn!(
                        session_id = %updated.id,
                        "更新 agent_profiles 失败，仍补发已摘除驱动的离线快照: {err}"
                    );
                    if let Err(persist_err) = live
                        .persist_snapshot(&self.engine, rev, &updated, None)
                        .await
                    {
                        tracing::warn!(
                            session_id = %updated.id,
                            "补发驱动离线快照失败: {persist_err}"
                        );
                    }
                }
                return Err(err);
            }
        }
        live.persist_snapshot(&self.engine, rev, &updated, None)
            .await?;
        Ok(self.engine.enrich(updated).await)
    }

    async fn sync_existing_profile_model(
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
}
