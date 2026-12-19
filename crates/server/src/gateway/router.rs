//! 将 `Command` 分发到会话、目录、厂商、鉴权与存储。

mod collab;
mod model_prefs;
mod web;

use std::path::PathBuf;
use std::sync::Arc;

use mesh_protocol::{
    Command, ErrorCode, ErrorPayload, Event, HubScope, HubSettings, Reply, RpcResult,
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
        Command::RenameCurrentLink { name } => {
            let detached = Arc::clone(state);
            let link_id = link_id.to_owned();
            run_detached(&state.detached_tasks, async move {
                match detached.auth.rename_link(&link_id, &name).await {
                    Ok(info) => {
                        notify_hub(&detached, HubScope::Links).await;
                        ok(Reply::Link(info))
                    }
                    Err(error) => fail(error),
                }
            })
            .await
        }
        // 鉴权通过后由连接层在响应写出时发出停机通知。
        Command::StopHub => ok(Reply::Ok),
        Command::RevokeLink { link_id: target } => {
            let detached = Arc::clone(state);
            let link_id = link_id.to_owned();
            run_detached(&state.detached_tasks, async move {
                match detached.auth.revoke_link(&link_id, &target).await {
                    Ok(true) => {
                        notify_hub(&detached, HubScope::Links).await;
                        ok(Reply::Ok)
                    }
                    Ok(false) => fail(ErrorPayload::new(ErrorCode::NotFound, target)),
                    Err(error) => fail(error),
                }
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
            Ok(sessions) => ok(Reply::Sessions { sessions }),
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
            let key = match idem_key(idempotency_key.as_deref(), &format!("create:{link_id}")) {
                Ok(key) => key,
                Err(error) => return fail(error),
            };
            let fp = idem_fingerprint(&("create", provider, &selection, &cwd, &title, permission));
            let detached = Arc::clone(state);
            run_detached_idempotent(
                &state.detached_tasks,
                &state.idempotency,
                key,
                fp,
                async move {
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
                        Ok(session) => {
                            model_prefs::remember_session_model(&detached, &session).await;
                            ok(Reply::Session(Box::new(session)))
                        }
                        Err(error) => fail(error),
                    }
                },
            )
            .await
        }
        Command::SwitchSessionAgent {
            session_id,
            provider,
            selection,
        } => {
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                match detached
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
                    Ok(session) => {
                        model_prefs::remember_session_model(&detached, &session).await;
                        ok(Reply::Session(Box::new(session)))
                    }
                    Err(error) => fail(error),
                }
            })
            .await
        }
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
            let key = match idem_key(
                idempotency_key.as_deref(),
                &format!("send:{link_id}:{session_id}"),
            ) {
                Ok(key) => key,
                Err(error) => return fail(error),
            };
            let fp = idem_fingerprint(&("send", &session_id, &text, &images, steer));
            let detached = Arc::clone(state);
            run_detached_idempotent(
                &state.detached_tasks,
                &state.idempotency,
                key,
                fp,
                async move {
                    match detached
                        .sessions
                        .send_message(&session_id, &text, images, steer)
                        .await
                    {
                        Ok((queued, queue_id)) => ok(Reply::MessageAccepted { queued, queue_id }),
                        Err(error) => fail(error),
                    }
                },
            )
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
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                ack(detached.sessions.interrupt_session(&session_id).await)
            })
            .await
        }
        Command::InterruptSessionAll { session_id } => {
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                collab::interrupt_session_all(&detached, &session_id).await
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
            collab::get_turn_events(state, &parent_id, &child_id, &turn_id, after_seq, limit).await
        }
        Command::RespondApproval {
            session_id,
            approval_id,
            decision,
        } => {
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                ack(detached
                    .sessions
                    .respond_approval(&session_id, &approval_id, decision)
                    .await)
            })
            .await
        }
        Command::RespondQuestion {
            session_id,
            question_id,
            answer,
        } => {
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                ack(detached
                    .sessions
                    .respond_question(&session_id, &question_id, &answer)
                    .await)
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
        } => match state
            .sessions
            .set_model(&session_id, &model, effort, fast, thinking, context_tier)
            .await
        {
            Ok(session) => {
                model_prefs::remember_session_model(state, &session).await;
                ok(Reply::Session(Box::new(session)))
            }
            Err(error) => fail(error),
        },
        Command::SetSessionPermission {
            session_id,
            permission,
        } => session_reply(state.sessions.set_permission(&session_id, permission).await),
        Command::RenameSession { session_id, title } => {
            session_reply(state.sessions.rename_session(&session_id, &title).await)
        }
        Command::ArchiveSession {
            session_id,
            archived,
        } => join_detached(spawn_archive(Arc::clone(state), session_id, archived)).await,
        Command::PinSession { session_id, pinned } => {
            session_reply(state.sessions.pin_session(&session_id, pinned).await)
        }
        Command::MarkSessionRead { session_id } => {
            session_reply(state.sessions.mark_session_read(&session_id).await)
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
            session_reply(state.sessions.wake_session(&session_id).await)
        }
        Command::SleepSession { session_id } => {
            session_reply(state.sessions.sleep_session(&session_id).await)
        }
        Command::ListExternalMcps => list_external_mcps_reply(state).await,
        Command::SaveExternalMcp { server } => {
            let normalized = match crate::gateway::mcp::validate_and_normalize_mcp(server) {
                Ok(item) => item,
                Err(error) => return fail(error),
            };
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                if let Err(error) = detached.store.save_external_mcp(&normalized).await {
                    return fail(error);
                }
                after_mcp_change(&detached).await
            })
            .await
        }
        Command::DeleteExternalMcp { name } => {
            let detached = Arc::clone(state);
            run_detached(&state.detached_tasks, async move {
                let trimmed = name.trim();
                match detached.store.delete_external_mcp(trimmed).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return fail(ErrorPayload::new(
                            ErrorCode::NotFound,
                            format!("外部 MCP 不存在: {trimmed}"),
                        ));
                    }
                    Err(error) => return fail(error),
                }
                after_mcp_change(&detached).await
            })
            .await
        }
        Command::ReadServerLog { tail_lines } => {
            let dir = PathBuf::from(&state.meta.data_dir);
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
        other => match web::dispatch_if_web(state, conn_id, other).await {
            Ok(result) => result,
            Err(cmd) => workspace::dispatch(state, *cmd).await,
        },
    }
}

/// 独立任务一经启动即负责提交和清理；按会话串行化归档提交与资源收尾/重开，防止并发交错。
pub(super) fn spawn_archive(
    state: Arc<AppState>,
    session_id: String,
    archived: bool,
) -> tokio::task::JoinHandle<RpcResult> {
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
        session_reply(result)
    })
}

fn session_reply(
    result: Result<mesh_protocol::Session, crate::sessions::SessionError>,
) -> RpcResult {
    match result {
        Ok(session) => ok(Reply::Session(Box::new(session))),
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
