//! 将 `Command` 分发到会话、目录、厂商、鉴权与存储。

mod collab;
mod model_prefs;
mod web;

use mesh_protocol::{
    Command, ErrorCode, ErrorPayload, Event, HubScope, HubSettings, Reply, RpcResult,
};
use mesh_transport::sanitize_relay_url_for_pairing;
use std::sync::Arc;

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::idempotency::IdempotencyCache;
use crate::gateway::mcp::validate_and_normalize_mcp;
use crate::gateway::settings;
use crate::gateway::workspace;
use crate::sessions::{CreateSessionParams, SwitchAgentParams};

/// 按身份分发一条指令。未配对连接只能兑换配对码。
pub(crate) async fn dispatch(
    state: &Arc<AppState>,
    conn_id: uuid::Uuid,
    principal: Option<&Principal>,
    peer: &str,
    command: Command,
) -> RpcResult {
    let current_link = if let Some(principal) = principal {
        // 不信任握手时的快照，已撤销连接上的后续指令必须失败。
        let info = match state.auth.link(&principal.link_id).await {
            Ok(info) => info,
            Err(err) => return fail(err),
        };
        Some(info)
    } else if !matches!(command, Command::RedeemPairingCode { .. }) {
        return fail(ErrorCode::Unauthorized);
    } else {
        None
    };
    let link_id = current_link.as_ref().map_or("", |info| info.id.as_str());
    match command {
        Command::GetHubSettings => {
            // 中继注册口令（?token=...）严格只写不回显，防止设备失窃或被撤销后仍持有私有中继口令。
            let settings = public_settings(state.settings.get().await);
            ok(Reply::HubSettings(settings))
        }
        Command::UpdateHubSettings {
            name,
            idle_minutes,
            enabled_models,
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
                enabled_models,
                delegated_models,
                relay_url,
                auto_compact,
                browser_mcp_enabled,
                hidden_models,
                pinned_models,
            };
            // 一旦开始落盘，断连也不能中断后续发布或提前释放更新锁。
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                match settings::apply(&detached, patch).await {
                    Ok(settings) => {
                        notify_hub(&detached, HubScope::Settings).await;
                        ok(Reply::HubSettings(public_settings(settings)))
                    }
                    Err(error) => fail(error),
                }
            })
            .await
        }
        Command::CreatePairingCode => {
            let current = state.settings.get().await;
            let lan_addrs = state.lan_addrs();
            match state
                .auth
                .create_pairing_code(&current.name, &lan_addrs, current.relay_url.as_deref())
                .await
            {
                Ok((code, expires_at)) => ok(Reply::PairingCode { code, expires_at }),
                Err(error) => fail(error),
            }
        }
        Command::RedeemPairingCode { code, link_name } => {
            let detached = Arc::clone(state);
            let peer = peer.to_owned();
            run_detached(&state.detached_tasks, async move {
                match detached
                    .auth
                    .redeem_pairing_code(&peer, &code, &link_name)
                    .await
                {
                    Ok((_link, token)) => {
                        notify_hub(&detached, HubScope::Links).await;
                        ok(Reply::Paired { token })
                    }
                    Err(error) => fail(error),
                }
            })
            .await
        }
        Command::ListLinks => match state.auth.list_links().await {
            Ok(links) => ok(Reply::Links { links }),
            Err(error) => fail(error),
        },
        Command::RenameCurrentLink { name } => match state.auth.rename_link(link_id, &name).await {
            Ok(info) => {
                notify_hub(state, HubScope::Links).await;
                ok(Reply::Link(info))
            }
            Err(error) => fail(error),
        },
        // 鉴权通过后由连接层在响应写出时发出停机通知。
        Command::StopHub => ok(Reply::Ok),
        Command::RevokeLink { link_id: target } => {
            match state.auth.revoke_link(link_id, &target).await {
                Ok(true) => {
                    notify_hub(state, HubScope::Links).await;
                    ok(Reply::Ok)
                }
                Ok(false) => fail(ErrorPayload::new(ErrorCode::NotFound, target)),
                Err(error) => fail(error),
            }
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
            ok(Reply::Providers { providers })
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
            ok(Reply::Quotas { quotas })
        }
        Command::ListSessions {
            include_archived,
            query,
        } => match state
            .sessions
            .list_sessions(include_archived, query.as_deref())
            .await
        {
            Ok(mut sessions) => {
                enrich_sessions(state, &mut sessions).await;
                ok(Reply::Sessions { sessions })
            }
            Err(error) => fail(error),
        },
        Command::CreateSession {
            provider,
            selection,
            cwd,
            title,
            permission,
            idempotency_key,
        } => {
            let key = idem_key(idempotency_key.as_deref(), &format!("create:{link_id}"));
            let detached = Arc::clone(state);
            run_detached_idempotent(&state.detached_tasks, &state.idempotency, key, async move {
                match detached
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
                    .await
                {
                    Ok(mut session) => {
                        model_prefs::remember_session_model(&detached, &session).await;
                        enrich_session(&detached, &mut session).await;
                        ok(Reply::Session(Box::new(session)))
                    }
                    Err(error) => fail(error),
                }
            })
            .await
        }
        Command::SwitchSessionAgent {
            session_id,
            provider,
            selection,
        } => match state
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
            .await
        {
            Ok(mut session) => {
                model_prefs::remember_session_model(state, &session).await;
                enrich_session(state, &mut session).await;
                ok(Reply::Session(Box::new(session)))
            }
            Err(error) => fail(error),
        },
        Command::ListPending => collab::list_pending(state).await,
        Command::GetCollabSnapshot { parent_id } => collab::snapshot(state, &parent_id).await,
        Command::GetSession {
            session_id,
            before_seq,
            limit,
        } => collab::get_session(state, &session_id, before_seq, limit).await,
        Command::GetSessionHistory {
            session_id,
            before_seq,
            limit,
        } => collab::get_session_history(state, &session_id, before_seq, limit).await,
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
            );
            let detached = Arc::clone(state);
            run_detached_idempotent(&state.detached_tasks, &state.idempotency, key, async move {
                match detached
                    .sessions
                    .send_message(&session_id, &text, images, steer)
                    .await
                {
                    Ok((queued, queue_id)) => ok(Reply::MessageAccepted { queued, queue_id }),
                    Err(error) => fail(error),
                }
            })
            .await
        }
        Command::PromoteQueuedMessage {
            session_id,
            queue_id,
        } => {
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                match detached
                    .sessions
                    .promote_queued_message(&session_id, &queue_id)
                    .await
                {
                    Ok((queued, queue_id)) => ok(Reply::MessageAccepted { queued, queue_id }),
                    Err(error) => fail(error),
                }
            })
            .await
        }
        Command::CancelQueuedMessage {
            session_id,
            queue_id,
        } => match state
            .sessions
            .cancel_queued_message(&session_id, &queue_id)
            .await
        {
            Ok(removed) => ok(Reply::QueuedMessage {
                message: Box::new(removed),
            }),
            Err(error) => fail(error),
        },
        Command::InterruptSession { session_id } => {
            ack(state.sessions.interrupt_session(&session_id).await)
        }
        Command::InterruptSessionAll { session_id } => {
            collab::interrupt_session_all(state, &session_id).await
        }
        Command::GetCollabTurnEvents {
            parent_id,
            child_id,
            turn_id,
            after_seq,
            limit,
        } => {
            collab::get_turn_events(state, &parent_id, &child_id, &turn_id, after_seq, limit).await
        }
        Command::RespondApproval {
            session_id,
            approval_id,
            decision,
        } => ack(state
            .sessions
            .respond_approval(&session_id, &approval_id, decision)
            .await),
        Command::RespondQuestion {
            session_id,
            question_id,
            answer,
        } => ack(state
            .sessions
            .respond_question(&session_id, &question_id, &answer)
            .await),
        Command::SetSessionModel {
            session_id,
            model,
            effort,
            fast,
            thinking,
            context_tier,
        } => match state
            .sessions
            .set_model(&session_id, &model, effort, fast, thinking, context_tier)
            .await
        {
            Ok(mut session) => {
                model_prefs::remember_session_model(state, &session).await;
                enrich_session(state, &mut session).await;
                ok(Reply::Session(Box::new(session)))
            }
            Err(error) => fail(error),
        },
        Command::SetSessionPermission {
            session_id,
            permission,
        } => {
            session_reply(
                state,
                state.sessions.set_permission(&session_id, permission).await,
            )
            .await
        }
        Command::RenameSession { session_id, title } => {
            session_reply(
                state,
                state.sessions.rename_session(&session_id, &title).await,
            )
            .await
        }
        Command::ArchiveSession {
            session_id,
            archived,
        } => join_detached(spawn_archive(Arc::clone(state), session_id, archived)).await,
        Command::PinSession { session_id, pinned } => {
            session_reply(state, state.sessions.pin_session(&session_id, pinned).await).await
        }
        Command::MarkSessionRead { session_id } => {
            session_reply(state, state.sessions.mark_session_read(&session_id).await).await
        }
        Command::CompactSession { session_id } => {
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                ack(detached.sessions.compact_session(&session_id).await)
            })
            .await
        }
        Command::ListProcesses => ok(Reply::Processes {
            processes: state.sessions.list_processes().await,
        }),
        Command::WakeSession { session_id } => {
            session_reply(state, state.sessions.wake_session(&session_id).await).await
        }
        Command::SleepSession { session_id } => {
            session_reply(state, state.sessions.sleep_session(&session_id).await).await
        }
        Command::ListExternalMcps => list_external_mcps_reply(state).await,
        Command::SaveExternalMcp { server } => {
            let normalized = match validate_and_normalize_mcp(server) {
                Ok(item) => item,
                Err(error) => return fail(error),
            };
            if let Err(error) = state.store.save_external_mcp(&normalized).await {
                return fail(error);
            }
            after_mcp_change(state).await
        }
        Command::DeleteExternalMcp { name } => {
            let trimmed = name.trim();
            match state.store.delete_external_mcp(trimmed).await {
                Ok(true) => {}
                Ok(false) => {
                    return fail(ErrorPayload::new(
                        ErrorCode::NotFound,
                        format!("外部 MCP 不存在: {trimmed}"),
                    ));
                }
                Err(error) => return fail(error),
            }
            after_mcp_change(state).await
        }
        Command::ReadServerLog { tail_lines } => {
            let dir = std::path::PathBuf::from(&state.meta.data_dir);
            let lines = tail_lines.unwrap_or(400);
            match tokio::task::spawn_blocking(move || {
                crate::logging::read_server_log_tail(&dir, lines)
            })
            .await
            {
                Ok(Ok((path, content, truncated, size_bytes))) => ok(Reply::ServerLog {
                    path,
                    content,
                    truncated,
                    size_bytes,
                }),
                Ok(Err(err)) => fail(ErrorPayload::new(ErrorCode::Workspace, err)),
                Err(err) => fail(ErrorPayload::new(ErrorCode::Workspace, err.to_string())),
            }
        }
        other => match web::dispatch_if_web(state, other).await {
            Ok(result) => result,
            Err(cmd) => workspace::dispatch(state, conn_id, *cmd).await,
        },
    }
}

/// 独立任务一经启动即负责提交和清理；连接取消只会丢弃等待结果的句柄。
pub(super) fn spawn_archive(
    state: Arc<AppState>,
    session_id: String,
    archived: bool,
) -> tokio::task::JoinHandle<RpcResult> {
    let permit = state.detached_tasks.track();
    tokio::spawn(async move {
        let _permit = permit;
        let result = state.sessions.archive_session(&session_id, archived).await;
        if archived {
            workspace::cleanup_if_archived(&state, &session_id, result.is_ok()).await;
        }
        session_reply(&state, result).await
    })
}

async fn join_detached(handle: tokio::task::JoinHandle<RpcResult>) -> RpcResult {
    handle
        .await
        .unwrap_or_else(|err| fail(ErrorPayload::new(ErrorCode::Storage, err.to_string())))
}

/// 将服务端写操作脱离连接取消边界执行，并登记停机跟踪，确保落盘、回滚与广播完整收敛。
async fn run_detached<F>(tasks: &Arc<crate::gateway::DetachedTasks>, fut: F) -> RpcResult
where
    F: Future<Output = RpcResult> + Send + 'static,
{
    let permit = tasks.track();
    join_detached(tokio::spawn(async move {
        let _permit = permit;
        fut.await
    }))
    .await
}

/// 先原子占位幂等键，再将占位句柄移入独立任务执行；断连只放弃等回包，服务端完成后自动封存结果。
async fn run_detached_idempotent<F>(
    tasks: &Arc<crate::gateway::DetachedTasks>,
    cache: &Arc<IdempotencyCache>,
    key: Option<String>,
    fut: F,
) -> RpcResult
where
    F: Future<Output = RpcResult> + Send + 'static,
{
    let reservation = match cache.reserve(key).await {
        Ok(guard) => guard,
        Err(cached) => return RpcResult::Ok(cached),
    };
    run_detached(tasks, async move {
        let result = fut.await;
        if let RpcResult::Ok(reply) = &result {
            reservation.complete(reply);
        }
        result
    })
    .await
}

const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

fn idem_key(raw: Option<&str>, prefix: &str) -> Option<String> {
    raw.map(str::trim)
        .filter(|k| !k.is_empty() && k.len() <= MAX_IDEMPOTENCY_KEY_LEN)
        .map(|k| format!("{prefix}:{k}"))
}

pub(super) async fn enrich_session(state: &AppState, session: &mut mesh_protocol::Session) {
    let settings = state.settings.get().await;
    let policy = settings
        .auto_compact
        .get(&session.provider)
        .map(String::as_str);
    session.auto_compact_threshold =
        mesh_providers::auto_compact_threshold(session.provider, policy, session.context_limit);
}

async fn enrich_sessions(state: &AppState, sessions: &mut [mesh_protocol::Session]) {
    let settings = state.settings.get().await;
    for session in sessions {
        let policy = settings
            .auto_compact
            .get(&session.provider)
            .map(String::as_str);
        session.auto_compact_threshold =
            mesh_providers::auto_compact_threshold(session.provider, policy, session.context_limit);
    }
}

async fn session_reply(
    state: &AppState,
    result: Result<mesh_protocol::Session, crate::sessions::SessionError>,
) -> RpcResult {
    match result {
        Ok(mut session) => {
            enrich_session(state, &mut session).await;
            ok(Reply::Session(Box::new(session)))
        }
        Err(error) => fail(error),
    }
}

async fn list_external_mcps_reply(state: &AppState) -> RpcResult {
    match state.store.list_external_mcps().await {
        Ok(servers) => ok(Reply::ExternalMcps { servers }),
        Err(error) => fail(error),
    }
}

async fn after_mcp_change(state: &AppState) -> RpcResult {
    state.sessions.mark_all_mcp_dirty().await;
    notify_hub(state, HubScope::Mcps).await;
    list_external_mcps_reply(state).await
}

fn ack(result: Result<(), crate::sessions::SessionError>) -> RpcResult {
    result.map_or_else(fail, |()| ok(Reply::Ok))
}

pub(crate) fn ok(reply: Reply) -> RpcResult {
    RpcResult::Ok(Box::new(reply))
}

pub(crate) fn fail(error: impl Into<ErrorPayload>) -> RpcResult {
    RpcResult::Err(error.into())
}

async fn notify_hub(state: &AppState, scope: HubScope) {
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
