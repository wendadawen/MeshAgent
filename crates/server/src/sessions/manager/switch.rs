//! 会话中途切换 Agent 与同厂商模型切换：跨厂商保留各自原生线程与挂起异步提问，同厂商复用 `set_model`。

use std::sync::Arc;

use mesh_protocol::{Event, ModelPref, ModelSelection, ProviderKind, Session, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine;
use crate::sessions::live::{
    LiveSession, STOP_DRIVER_TIMEOUT, is_busy, spawn_stop_driver, stop_driver_bounded,
};
use crate::sessions::manager::SessionManager;
use crate::sessions::pump::compute_pending_summary;
use crate::sessions::records::{ResolvedModel, resolve_provider_model};
use crate::storage::AgentProfile;
use crate::util::now_ms;

fn apply_resolved_to_session(
    session: &mut Session,
    provider: ProviderKind,
    resolved: &ResolvedModel,
    window_reset: bool,
) {
    session.model.clone_from(&resolved.model);
    session.effort.clone_from(&resolved.effort);
    session.fast = resolved.fast;
    session.thinking = resolved.thinking;
    session.context_tier.clone_from(&resolved.context_tier);
    if let Some(pref) = session.agent_models.get_mut(&provider) {
        pref.model.clone_from(&resolved.model);
        pref.effort.clone_from(&resolved.effort);
        pref.fast = resolved.fast;
        pref.thinking = resolved.thinking;
        pref.context_tier.clone_from(&resolved.context_tier);
    }
    if window_reset {
        session.context_used = None;
        session.context_limit = 0;
    }
}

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
        let probed = self.engine.providers.probe_one(params.provider).await;
        let _action = live.action.lock().await;
        let mut ended = false;
        let result = self.switch_locked(&live, params, probed, &mut ended).await;
        self.settle_ended_wait(&live, ended).await?;
        result
    }

    async fn switch_locked(
        &self,
        live: &Arc<LiveSession>,
        params: SwitchAgentParams,
        probed: Option<mesh_protocol::ProviderInfo>,
        ended_wait: &mut bool,
    ) -> Result<Session, SessionError> {
        let prev = {
            let state = live.inner.lock().await;
            if state.session.archived {
                return Err(SessionError::Archived);
            }
            // 等待自动继续时允许切换，排队消息随后按新 Agent 继续。
            if !state.waiting_resume() && (is_busy(state.session.status) || !state.queue.is_empty())
            {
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
            mut effort,
            mut fast,
            mut thinking,
            mut context_tier,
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
        // 跨厂商切到未收录且无历史档案的未知模型时，丢弃未经校验的扩展选项，防止源模型参数泄漏。
        if prev.provider != params.provider
            && saved.is_none_or(|p| p.model != model)
            && !probed
                .as_ref()
                .is_some_and(|info| info.models.iter().any(|m| m.id == model))
        {
            effort = None;
            fast = false;
            thinking = false;
            context_tier = None;
        }

        // 子会话切 Agent / 模型必须受全局派工授权白名单约束。
        if prev.parent_id.is_some() && !self.is_model_delegated(params.provider, &model).await? {
            return Err(SessionError::InvalidInput(format!(
                "模型 {}:{} 未获全局派工授权或当前不可用",
                params.provider.as_str(),
                model
            )));
        }

        if prev.provider == params.provider
            && prev.model == model
            && prev.effort == effort
            && prev.fast == fast
            && prev.thinking == thinking
            && prev.context_tier == context_tier
        {
            return Ok(self.engine.enrich(prev).await);
        }

        *ended_wait = crate::sessions::resume::end_wait(&self.engine, live).await?;
        let prev = live.inner.lock().await.session.clone();

        if prev.provider == params.provider {
            return self
                .apply_model_locked(
                    live,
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

        // 仅当 prev 为初始厂商，或最近一次切入后确实建立原生线程且完成了非压缩回合，
        // 才推进 outgoing_last_seq；避免首轮失败（external_id=None）或压缩失败/空跑误推进交接游标。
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
            None => {
                prev.external_id.is_some()
                    && self
                        .has_successful_non_compact_turn_after(&prev.id, 0)
                        .await?
            }
            Some(switch_seq) if prev_saved_seq > switch_seq => true,
            Some(switch_seq) if prev.external_id.is_some() => {
                self.has_successful_non_compact_turn_after(&prev.id, switch_seq)
                    .await?
            }
            Some(_) => false,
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
            updated.pinned_at = state.session.pinned_at;
            updated.pending_summary =
                compute_pending_summary(&state.pending, &state.pending_questions);
        }
        let taken_driver = {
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
            let driver = {
                let mut state = live.inner.lock().await;
                let (driver, _) = state.take_driver();
                state.session = updated.clone();
                *gate = state.advance_rev();
                driver
            };
            for envelope in events {
                let _ = self.engine.events.send(envelope);
            }
            driver
        };
        drop(gate);
        if let Some(driver) = taken_driver {
            spawn_stop_driver(driver);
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

        let mut synced_driver: Option<(Arc<dyn mesh_providers::DriverSession>, u64, ModelPref)> =
            None;
        let mut taken_driver = None;
        let mut offline_snap = None;
        let mut updated_opt = None;
        for _ in 0..=MAX_SYNC_RETRIES {
            let (sync_target, expected_gen) = {
                let mut state = live.inner.lock().await;
                if state.session.archived {
                    return Err(SessionError::Archived);
                }
                let detach_for_auto_compact = window_reset
                    && state.can_detach_driver()
                    && state.driver.is_some()
                    && state.applied_auto_compact != next_auto_compact;
                let target = if !detach_for_auto_compact
                    && synced_driver
                        .as_ref()
                        .is_none_or(|(_, g, _)| *g != state.driver_gen)
                    && let Some(driver) = state.driver.clone()
                {
                    let prev_pref = ModelPref {
                        model: state.session.model.clone(),
                        effort: state.session.effort.clone(),
                        fast: state.session.fast,
                        thinking: state.session.thinking,
                        context_tier: state.session.context_tier.clone(),
                    };
                    Some((driver, state.driver_gen, prev_pref))
                } else {
                    if detach_for_auto_compact {
                        let (drv, off) = state.take_driver();
                        taken_driver = drv;
                        offline_snap = off;
                    }
                    None
                };
                (target, state.driver_gen)
            };
            if let Some((driver, generation, prev_pref)) = sync_target {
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
                synced_driver = Some((driver, generation, prev_pref));
                continue;
            }
            if let Some(driver) = taken_driver.take() {
                stop_driver_bounded(driver, STOP_DRIVER_TIMEOUT).await;
            }
            let mut gen_mismatch = false;
            let mut installed_during_commit = false;
            let res = live
                .commit_session_update(
                    &self.engine,
                    |state| {
                        if state.session.archived {
                            return Err(SessionError::Archived);
                        }
                        if state.driver_gen != expected_gen {
                            gen_mismatch = true;
                            return Err(SessionError::Busy);
                        }
                        let mut updated = state.session.clone();
                        apply_resolved_to_session(&mut updated, provider, &resolved, window_reset);
                        updated.updated_at = now_ms();
                        Ok(updated)
                    },
                    |state, saved| {
                        installed_during_commit = state.driver_gen != expected_gen;
                        apply_resolved_to_session(
                            &mut state.session,
                            provider,
                            &resolved,
                            window_reset,
                        );
                        state.session.updated_at = saved.updated_at;
                        let next_label = state
                            .current_turn
                            .as_ref()
                            .is_some_and(|turn| turn.initializing.is_some())
                            .then(|| engine::format_model_label(&state.session));
                        if let Some(turn) = state.current_turn.as_mut() {
                            if let Some(label) = next_label {
                                turn.model_label = label;
                            } else if window_reset {
                                turn.reset_context_on_finish = true;
                            }
                        }
                    },
                )
                .await;
            match res {
                Ok(updated) => {
                    if installed_during_commit {
                        self.resync_driver_model_or_retire(
                            live,
                            &resolved,
                            window_reset,
                            &next_auto_compact,
                        )
                        .await;
                    }
                    updated_opt = Some(updated);
                    break;
                }
                Err(_) if gen_mismatch => continue,
                Err(err) => {
                    // 落盘失败时回滚已同步的活跃驱动模型；回滚失败则摘除驱动并同步收尾活跃回合。
                    if let Some((driver, driver_gen, prev_pref)) = synced_driver
                        && driver
                            .set_model(
                                &prev_pref.model,
                                prev_pref.effort.as_deref(),
                                prev_pref.fast,
                                prev_pref.thinking,
                                prev_pref.context_tier.as_deref(),
                            )
                            .await
                            .is_err()
                    {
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
                                false,
                                "模型落盘失败且回滚驱动失败，已收回驱动".into(),
                            )
                            .await;
                        }
                    }
                    if let Some((off_rev, off_snap)) = offline_snap {
                        let _ = live
                            .persist_snapshot(&self.engine, off_rev, &off_snap, None)
                            .await;
                    }
                    return Err(err);
                }
            }
        }
        let Some(mut updated) = updated_opt else {
            return Err(SessionError::Provider("驱动持续重建，未能同步模型".into()));
        };
        if let Ok(Some(pref)) = self
            .sync_existing_profile_model(&session_id, provider, &resolved)
            .await
            && updated.agent_models.get(&provider) != Some(&pref)
            && let Ok(prof_snap) = live
                .commit_session_update(
                    &self.engine,
                    |state| {
                        let mut snap = state.session.clone();
                        snap.agent_models.insert(provider, pref.clone());
                        Ok(snap)
                    },
                    |state, saved| {
                        state.session.agent_models = saved.agent_models.clone();
                    },
                )
                .await
        {
            updated = prof_snap;
        }
        Ok(self.engine.enrich(updated).await)
    }
}
