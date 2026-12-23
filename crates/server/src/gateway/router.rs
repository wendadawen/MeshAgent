//! 将 `Command` 分发到会话、目录、厂商、鉴权与存储。

mod session;
mod web;

use std::path::PathBuf;
use std::sync::Arc;

use mesh_protocol::{
    Command, ErrorCode, ErrorPayload, Event, HubScope, HubSettings, ModelPref, Reply, RpcResult,
    Session,
};
use mesh_transport::sanitize_relay_url_for_pairing;

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::idempotency::{
    idem_fingerprint, idem_key, join_detached, run_detached, run_detached_idempotent,
};
use crate::gateway::settings;
use crate::gateway::workspace;
use crate::sessions::{CreateSessionParams, SwitchAgentParams};

const DEFAULT_COLLAB_TURN_EVENTS_LIMIT: u32 = 200;
/// 严格小于会话层单页上限（500），保证 `page_limit + 1` 探针能准确计算 `has_more`。
const MAX_COLLAB_TURN_EVENTS_PAGE_LIMIT: u32 = 499;

/// 按身份分发一条指令。未配对连接只能兑换配对码。
pub(crate) async fn dispatch(
    state: &Arc<AppState>,
    conn_id: uuid::Uuid,
    principal: Option<&Principal>,
    peer: &str,
    command: Command,
) -> RpcResult {
    match Box::pin(dispatch_inner(state, conn_id, principal, peer, command)).await {
        Ok(reply) => ok(reply),
        Err(err) => fail(err),
    }
}

async fn dispatch_inner(
    state: &Arc<AppState>,
    conn_id: uuid::Uuid,
    principal: Option<&Principal>,
    peer: &str,
    command: Command,
) -> Result<Reply, ErrorPayload> {
    let current_link = if let Some(principal) = principal {
        // 不信任握手时的快照，已撤销连接上的后续指令必须失败。
        Some(state.auth.link(&principal.link_id).await?)
    } else if !matches!(command, Command::RedeemPairingCode { .. }) {
        return Err(ErrorCode::Unauthorized.into());
    } else {
        None
    };
    let link_id = current_link.as_ref().map_or("", |info| info.id.as_str());
    match command {
        Command::GetHubSettings => {
            // 中继注册口令（?token=...）严格只写不回显，防止设备失窃或被撤销后仍持有私有中继口令。
            Ok(Reply::HubSettings(public_settings(
                state.settings.get().await,
            )))
        }
        Command::UpdateHubSettings {
            name,
            idle_minutes,
            delegated_models,
            relay_url,
            auto_compact,
            browser_mcp_enabled,
            hidden_models,
            pinned_models,
        } => {
            let patch = settings::SettingsPatch {
                name,
                idle_minutes,
                delegated_models,
                relay_url,
                auto_compact,
                browser_mcp_enabled,
                hidden_models,
                pinned_models,
            };
            // 一旦开始落盘，断连也不能中断后续发布或提前释放更新锁。
            run_detached(state, |s| async move {
                let updated = settings::apply(&s, patch).await?;
                notify_hub(&s, HubScope::Settings).await;
                Ok(Reply::HubSettings(public_settings(updated)))
            })
            .await
        }
        Command::CreatePairingCode => {
            let current = state.settings.get().await;
            let lan_addrs = state.lan_addrs();
            let (code, expires_at) = state
                .auth
                .create_pairing_code(&current.name, &lan_addrs, current.relay_url.as_deref())
                .await?;
            Ok(Reply::PairingCode { code, expires_at })
        }
        Command::RedeemPairingCode { code, link_name } => {
            let peer = peer.to_owned();
            run_detached(state, |s| async move {
                let (_link, token) = s.auth.redeem_pairing_code(&peer, &code, &link_name).await?;
                notify_hub(&s, HubScope::Links).await;
                Ok(Reply::Paired { token })
            })
            .await
        }
        Command::ListLinks => Ok(Reply::Links {
            links: state.auth.list_links().await?,
        }),
        Command::RenameCurrentLink { name } => {
            let link_id = link_id.to_owned();
            run_detached(state, |s| async move {
                let info = s.auth.rename_link(&link_id, &name).await?;
                notify_hub(&s, HubScope::Links).await;
                Ok(Reply::Link(info))
            })
            .await
        }
        // 鉴权通过后由连接层在响应写出时发出停机通知。
        Command::StopHub => Ok(Reply::Ok),
        Command::RevokeLink { link_id: target } => {
            let link_id = link_id.to_owned();
            run_detached(state, |s| async move {
                if !s.auth.revoke_link(&link_id, &target).await? {
                    return Err(ErrorPayload::new(ErrorCode::NotFound, target));
                }
                notify_hub(&s, HubScope::Links).await;
                Ok(Reply::Ok)
            })
            .await
        }
        Command::ListProviders { force_refresh } => {
            let providers = if force_refresh {
                let (list, changed) = state.providers.refresh_all().await;
                if changed {
                    notify_hub(state, HubScope::Providers).await;
                }
                list
            } else {
                state.providers.probe_all().await
            };
            Ok(Reply::Providers { providers })
        }
        Command::ProbeProviderQuotas { provider } => {
            let quotas = state
                .providers
                .probe_quotas(provider)
                .await
                .into_iter()
                .map(|(provider, snap)| mesh_protocol::ProviderQuota {
                    provider,
                    logged_in: snap.logged_in,
                    plan_label: snap.plan_label,
                    buckets: snap.buckets,
                    checked_at: snap.checked_at,
                    stale: snap.stale,
                })
                .collect();
            Ok(Reply::Quotas { quotas })
        }
        Command::ListSessions {
            include_archived,
            query,
        } => Ok(Reply::Sessions {
            sessions: state
                .sessions
                .list_sessions(include_archived, query.as_deref())
                .await?,
        }),
        Command::CreateSession {
            provider,
            selection,
            cwd,
            title,
            permission,
            idempotency_key,
        } => {
            let key = idem_key(idempotency_key.as_deref(), &format!("create:{link_id}"))?;
            let fp = idem_fingerprint(&("create", provider, &selection, &cwd, &title, permission));
            run_detached_idempotent(state, key, fp, |s| async move {
                let session = s
                    .sessions
                    .create_session(CreateSessionParams {
                        provider,
                        model: selection.model,
                        effort: selection.effort,
                        fast: selection.fast,
                        thinking: selection.thinking,
                        context_tier: selection.context_tier,
                        cwd,
                        title,
                        permission,
                    })
                    .await?;
                remember_session_model(&s, &session).await;
                Ok(Reply::Session(Box::new(session)))
            })
            .await
        }
        Command::SwitchSessionAgent {
            session_id,
            provider,
            selection,
        } => {
            run_detached(state, |s| async move {
                let session = s
                    .sessions
                    .switch_session_agent(SwitchAgentParams {
                        session_id,
                        provider,
                        model: selection.model,
                        effort: selection.effort,
                        fast: selection.fast,
                        thinking: selection.thinking,
                        context_tier: selection.context_tier,
                    })
                    .await?;
                remember_session_model(&s, &session).await;
                Ok(Reply::Session(Box::new(session)))
            })
            .await
        }
        Command::ListPending => {
            let (approvals, questions) = state.sessions.list_pending().await;
            Ok(Reply::Pending {
                approvals,
                questions,
            })
        }
        Command::GetCollabSnapshot { parent_id } => Ok(Reply::CollabSnapshot {
            collab: state.sessions.list_collab_children(&parent_id).await?,
        }),
        Command::GetSession { session_id, limit } => {
            let detail = state
                .sessions
                .get_session_detail(&session_id, limit)
                .await?;
            let collab = if detail.session.parent_id.is_none() {
                state.sessions.list_collab_children(&session_id).await?
            } else {
                Vec::new()
            };
            Ok(Reply::SessionDetail {
                session: Box::new(detail.session),
                events: detail.events,
                has_more: detail.has_more,
                queue: detail.queue,
                queue_held: detail.queue_held,
                pending_approvals: detail.pending_approvals,
                pending_questions: detail.pending_questions,
                stats: detail.stats,
                collab,
            })
        }
        Command::GetSessionHistory {
            session_id,
            before_seq,
            limit,
        } => {
            let (events, has_more) = state
                .sessions
                .get_session_history(&session_id, before_seq, limit)
                .await?;
            Ok(Reply::SessionHistoryPage { events, has_more })
        }
        Command::SendMessage {
            session_id,
            text,
            images,
            steer,
            idempotency_key,
        } => {
            let key = idem_key(
                idempotency_key.as_deref(),
                &format!("send:{link_id}:{session_id}"),
            )?;
            let fp = idem_fingerprint(&("send", &session_id, &text, &images, steer));
            run_detached_idempotent(state, key, fp, |s| async move {
                let (queued, queue_id) = s
                    .sessions
                    .send_message(&session_id, &text, images, steer)
                    .await?;
                Ok(Reply::MessageAccepted { queued, queue_id })
            })
            .await
        }
        Command::PromoteQueuedMessage {
            session_id,
            queue_id,
        } => {
            run_detached(state, |s| async move {
                let (queued, queue_id) = s
                    .sessions
                    .promote_queued_message(&session_id, &queue_id)
                    .await?;
                Ok(Reply::MessageAccepted { queued, queue_id })
            })
            .await
        }
        Command::CancelQueuedMessage {
            session_id,
            queue_id,
        } => {
            run_detached(state, |s| async move {
                let removed = s
                    .sessions
                    .cancel_queued_message(&session_id, &queue_id)
                    .await?;
                Ok(Reply::QueuedMessage {
                    message: Box::new(removed),
                })
            })
            .await
        }
        Command::InterruptSession { session_id } => {
            run_detached(state, |s| async move {
                s.sessions.interrupt_session(&session_id).await?;
                Ok(Reply::Ok)
            })
            .await
        }
        Command::InterruptSessionAll { session_id } => {
            run_detached(state, |s| async move {
                s.sessions.interrupt_session_all(&session_id).await?;
                Ok(Reply::Ok)
            })
            .await
        }
        Command::GetCollabTurnEvents {
            parent_id,
            child_id,
            turn_id,
            after_seq,
            limit,
        } => {
            let page_limit = limit
                .unwrap_or(DEFAULT_COLLAB_TURN_EVENTS_LIMIT)
                .clamp(1, MAX_COLLAB_TURN_EVENTS_PAGE_LIMIT);
            let mut events = state
                .sessions
                .list_collab_turn_events(
                    &parent_id,
                    &child_id,
                    &turn_id,
                    after_seq,
                    page_limit.saturating_add(1),
                )
                .await?;
            let has_more = events.len() > page_limit as usize;
            if has_more {
                events.truncate(page_limit as usize);
            }
            Ok(Reply::CollabTurnEvents { events, has_more })
        }
        Command::RespondApproval {
            session_id,
            approval_id,
            decision,
            reason,
        } => {
            run_detached(state, |s| async move {
                s.sessions
                    .respond_approval(&session_id, &approval_id, decision, reason)
                    .await?;
                Ok(Reply::Ok)
            })
            .await
        }
        Command::RespondQuestion {
            session_id,
            question_id,
            answer,
        } => {
            run_detached(state, |s| async move {
                s.sessions
                    .respond_question(&session_id, &question_id, &answer)
                    .await?;
                Ok(Reply::Ok)
            })
            .await
        }
        Command::SetSessionModel {
            session_id,
            model,
            effort,
            fast,
            thinking,
            context_tier,
        } => {
            run_detached(state, |s| async move {
                let session = s
                    .sessions
                    .set_model(&session_id, &model, effort, fast, thinking, context_tier)
                    .await?;
                remember_session_model(&s, &session).await;
                Ok(Reply::Session(Box::new(session)))
            })
            .await
        }
        Command::SetSessionPermission {
            session_id,
            permission,
        } => {
            run_detached(state, |s| async move {
                let session = s.sessions.set_permission(&session_id, permission).await?;
                Ok(Reply::Session(Box::new(session)))
            })
            .await
        }
        Command::RenameSession { session_id, title } => Ok(Reply::Session(Box::new(
            state.sessions.rename_session(&session_id, &title).await?,
        ))),
        Command::ArchiveSession {
            session_id,
            archived,
        } => join_detached(spawn_archive(Arc::clone(state), session_id, archived)).await,
        Command::PinSession { session_id, pinned } => Ok(Reply::Session(Box::new(
            state.sessions.pin_session(&session_id, pinned).await?,
        ))),
        Command::ReorderPinnedSessions { session_ids } => Ok(Reply::Sessions {
            sessions: state.sessions.reorder_pinned_sessions(&session_ids).await?,
        }),
        Command::MarkSessionRead { session_id } => Ok(Reply::Session(Box::new(
            state.sessions.mark_session_read(&session_id).await?,
        ))),
        Command::CompactSession { session_id } => {
            run_detached(state, |s| async move {
                s.sessions.compact_session(&session_id).await?;
                Ok(Reply::Ok)
            })
            .await
        }
        Command::ListProcesses => Ok(Reply::Processes {
            processes: state.sessions.list_processes().await,
        }),
        Command::WakeSession { session_id } => Ok(Reply::Session(Box::new(
            state.sessions.wake_session(&session_id).await?,
        ))),
        Command::SleepSession { session_id } => Ok(Reply::Session(Box::new(
            state.sessions.sleep_session(&session_id).await?,
        ))),
        Command::ListExternalMcps => Ok(Reply::ExternalMcps {
            servers: state.store.list_external_mcps().await?,
        }),
        Command::SaveExternalMcp { server } => {
            let normalized = crate::gateway::mcp::validate_and_normalize_mcp(server)?;
            run_detached(state, |s| async move {
                s.store.save_external_mcp(&normalized).await?;
                after_mcp_change(&s).await
            })
            .await
        }
        Command::DeleteExternalMcp { name } => {
            run_detached(state, |s| async move {
                let trimmed = name.trim();
                if !s.store.delete_external_mcp(trimmed).await? {
                    return Err(ErrorPayload::new(
                        ErrorCode::NotFound,
                        format!("外部 MCP 不存在: {trimmed}"),
                    ));
                }
                after_mcp_change(&s).await
            })
            .await
        }
        Command::ReadServerLog { tail_lines } => {
            let dir = PathBuf::from(&state.meta.data_dir);
            let lines = tail_lines.unwrap_or(400);
            let (path, content, truncated, size_bytes) = tokio::task::spawn_blocking(move || {
                crate::logging::read_server_log_tail(&dir, lines)
            })
            .await
            .map_err(|err| ErrorPayload::new(ErrorCode::Workspace, err.to_string()))?
            .map_err(|err| ErrorPayload::new(ErrorCode::Workspace, err))?;
            Ok(Reply::ServerLog {
                path,
                content,
                truncated,
                size_bytes,
            })
        }
        other => match session::try_dispatch(state, conn_id, other).await? {
            Ok(reply) => Ok(reply),
            Err(remaining) => Box::pin(web::dispatch_or_workspace(state, conn_id, remaining)).await,
        },
    }
}

/// 独立任务一经启动即负责提交和清理；按会话串行化归档提交与资源收尾/重开，防止并发交错。
pub(super) fn spawn_archive(
    state: Arc<AppState>,
    session_id: String,
    archived: bool,
) -> tokio::task::JoinHandle<Result<Reply, ErrorPayload>> {
    let permit = state.detached_tasks.track();
    tokio::spawn(async move {
        let _permit = permit;
        let lock = state.archive_locks.acquire(&session_id).await;
        let result = {
            let _guard = lock.lock().await;
            let res = state.sessions.archive_session(&session_id, archived).await;
            if archived {
                workspace::cleanup_if_archived(&state, &session_id).await;
            } else {
                workspace::reopen_if_active(&state, &session_id).await;
            }
            res
        };
        drop(lock);
        state.archive_locks.prune(&session_id).await;
        Ok(Reply::Session(Box::new(result?)))
    })
}

async fn after_mcp_change(state: &AppState) -> Result<Reply, ErrorPayload> {
    state.sessions.mark_all_mcp_dirty().await;
    notify_hub(state, HubScope::Mcps).await;
    Ok(Reply::ExternalMcps {
        servers: state.store.list_external_mcps().await?,
    })
}

/// 仅在用户显式操作成功后落盘规范化模型偏好并广播设置变更，写失败绝不影响主业务结果。
pub(super) async fn remember_session_model(state: &AppState, session: &Session) {
    let pref = ModelPref {
        model: session.model.clone(),
        effort: session.effort.clone(),
        fast: session.fast,
        thinking: session.thinking,
        context_tier: session.context_tier.clone(),
    };
    match state
        .settings
        .record_model_pref(session.provider, pref)
        .await
    {
        Ok(true) => notify_hub(state, HubScope::Settings).await,
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                provider = session.provider.as_str(),
                "保存模型偏好失败，已忽略以保持主业务结果: {err}"
            );
        }
    }
}

pub(crate) fn ok(reply: Reply) -> RpcResult {
    RpcResult::Ok(Box::new(reply))
}

pub(crate) fn fail(error: impl Into<ErrorPayload>) -> RpcResult {
    RpcResult::Err(error.into())
}

pub(super) async fn notify_hub(state: &AppState, scope: HubScope) {
    if let Err(err) = state
        .sessions
        .publish_global(Event::HubInvalidated { scope })
        .await
    {
        tracing::warn!(?scope, "广播 Hub 控制面更新失败: {err}");
    }
}

/// 所有 Link 读取设置时均剥离中继查询口令。
fn public_settings(mut settings: HubSettings) -> HubSettings {
    settings.relay_url = settings
        .relay_url
        .as_deref()
        .map(sanitize_relay_url_for_pairing)
        .filter(|u| !u.is_empty());
    settings
}

#[cfg(test)]
#[path = "router_tests.rs"]
mod tests;
