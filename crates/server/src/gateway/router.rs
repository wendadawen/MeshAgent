//! 将 `Command` 分发到会话、目录、厂商、鉴权与存储。

use mesh_protocol::{
    Command, ErrorCode, ErrorPayload, Event, HubScope, HubSettings, LinkLevel, PermissionMode,
    Reply, RpcResult,
};
use mesh_transport::sanitize_relay_url_for_pairing;

use crate::gateway::AppState;
use crate::gateway::auth::{self, Principal};
use crate::gateway::auth_policy;
use crate::gateway::mcp::validate_and_normalize_mcp;
use crate::gateway::quotas;
use crate::gateway::settings;
use crate::gateway::stream::DEFAULT_CATCHUP_LIMIT;
use crate::gateway::workspace;
use crate::sessions::{CreateSessionParams, SwitchAgentParams};

/// 按身份分发一条指令。未配对连接只能兑换配对码。
pub(crate) async fn dispatch(
    state: &AppState,
    principal: Option<&Principal>,
    peer: &str,
    command: Command,
) -> RpcResult {
    let current_link = if let Some(principal) = principal {
        // 每次指令均以存储层权威权限为准，确保降级/撤销在已有长连接上立刻生效。
        let info = match state.auth.link(&principal.link_id).await {
            Ok(info) => info,
            Err(err) => return fail(err),
        };
        let fresh = Principal {
            link_id: info.id.clone(),
            level: info.level,
        };
        if let Err(payload) = auth::authorize(&fresh, &command) {
            return RpcResult::Err(payload);
        }
        if fresh.level < LinkLevel::Admin
            && let Err(payload) = auth_policy::authorize_write_target(state, &command).await
        {
            return RpcResult::Err(payload);
        }
        Some(info)
    } else if !matches!(command, Command::RedeemPairingCode { .. }) {
        return fail(ErrorCode::Unauthorized);
    } else {
        None
    };
    let is_admin = current_link
        .as_ref()
        .is_some_and(|info| info.level == LinkLevel::Admin);
    let link_id = current_link.as_ref().map_or("", |info| info.id.as_str());
    match command {
        Command::Ping => ok(Reply::Pong {
            server_time: chrono::Utc::now().timestamp_millis(),
        }),
        Command::ServerInfo => ok(Reply::ServerInfo(state.server_info().await)),
        Command::GetHubSettings => {
            // 中继注册口令（?token=...）严格只写不回显，防止管理员设备失窃或被撤销后仍持有私有中继口令。
            let settings = sanitize_settings_for_write(state.settings.get().await);
            ok(Reply::HubSettings(settings))
        }
        Command::UpdateHubSettings {
            name,
            idle_minutes,
            enabled_models,
            relay_url,
            auto_compact,
        } => match settings::apply(
            state,
            name,
            idle_minutes,
            enabled_models,
            relay_url,
            auto_compact,
        )
        .await
        {
            Ok(settings) => {
                notify_hub(state, HubScope::Settings).await;
                ok(Reply::HubSettings(sanitize_settings_for_write(settings)))
            }
            Err(error) => fail(error),
        },
        Command::CreatePairingCode { level } => {
            let current = state.settings.get().await;
            let lan_addrs = state.lan_addrs();
            match state
                .auth
                .create_pairing_code(
                    level,
                    &current.name,
                    &lan_addrs,
                    current.relay_url.as_deref(),
                )
                .await
            {
                Ok((code, expires_at)) => ok(Reply::PairingCode { code, expires_at }),
                Err(error) => fail(error),
            }
        }
        Command::RedeemPairingCode { code, link_name } => {
            match state
                .auth
                .redeem_pairing_code(peer, &code, &link_name)
                .await
            {
                Ok((link, token)) => {
                    notify_hub(state, HubScope::Links).await;
                    ok(Reply::Paired { link, token })
                }
                Err(error) => fail(error),
            }
        }
        Command::ListLinks => match state.auth.list_links().await {
            Ok(links) => ok(Reply::Links { links }),
            Err(error) => fail(error),
        },
        Command::CurrentLink => match current_link {
            Some(info) => ok(Reply::Link(info)),
            None => fail(ErrorCode::Unauthorized),
        },
        Command::RenameCurrentLink { name } => match state.auth.rename_link(link_id, &name).await {
            Ok(info) => {
                notify_hub(state, HubScope::Links).await;
                ok(Reply::Link(info))
            }
            Err(error) => fail(error),
        },
        Command::StopHub => {
            // 延后一个极短窗口再触发优雅停机，确保 Reply::Ok 先刷回请求方连接再断开监听。
            let notify = std::sync::Arc::clone(&state.stop_request);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                notify.notify_one();
            });
            ok(Reply::Ok)
        }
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
        Command::UpdateLinkLevel {
            link_id: target,
            level,
        } => match state.auth.update_link_level(&target, level).await {
            Ok(info) => {
                notify_hub(state, HubScope::Links).await;
                ok(Reply::Link(info))
            }
            Err(error) => fail(error),
        },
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
            match quotas::probe_quotas(state, provider).await {
                Ok(quotas) => ok(Reply::Quotas { quotas }),
                Err(error) => fail(error),
            }
        }
        Command::ListDirs { path } => match state.fs.list_dirs(path.as_deref()).await {
            Ok(listing) => ok(Reply::Dirs {
                current: listing.current,
                parent: listing.parent,
                entries: listing.entries,
            }),
            Err(error) => fail(error),
        },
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
            model,
            effort,
            fast,
            thinking,
            context_tier,
            cwd,
            title,
            permission,
            roster,
            idempotency_key,
        } => {
            let idem_key = idempotency_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(|k| format!("create:{link_id}:{k}"));
            if let Some(ref key) = idem_key
                && let Some(cached) = state.idempotency.get(key).await
            {
                return ok(cached);
            }
            // 非管理员的 Auto 已被 auth::authorize 拒绝，此处仅确保未显式指定时默认 Ask。
            let permission = if is_admin {
                permission
            } else {
                Some(PermissionMode::Ask)
            };
            match state
                .sessions
                .create_session(CreateSessionParams {
                    provider,
                    model,
                    effort,
                    fast,
                    thinking,
                    context_tier,
                    cwd,
                    title,
                    permission,
                    roster,
                })
                .await
            {
                Ok(session) => {
                    let reply = Reply::Session(Box::new(session));
                    if let Some(key) = idem_key {
                        state.idempotency.put(key, reply.clone()).await;
                    }
                    ok(reply)
                }
                Err(error) => fail(error),
            }
        }
        Command::SwitchSessionAgent {
            session_id,
            provider,
            model,
            effort,
            fast,
            thinking,
            context_tier,
        } => match state
            .sessions
            .switch_session_agent(SwitchAgentParams {
                session_id,
                provider,
                model,
                effort,
                fast,
                thinking,
                context_tier,
            })
            .await
        {
            Ok(session) => ok(Reply::Session(Box::new(session))),
            Err(error) => fail(error),
        },
        Command::GetSession {
            session_id,
            before_seq,
            limit,
        } => match state
            .sessions
            .get_session_detail(&session_id, before_seq, limit)
            .await
        {
            Ok(detail) => ok(Reply::SessionDetail {
                session: Box::new(detail.session),
                events: detail.events,
                has_more: detail.has_more,
                queue: detail.queue,
                pending_approvals: detail.pending_approvals,
                pending_questions: detail.pending_questions,
                stats: detail.stats,
            }),
            Err(error) => fail(error),
        },
        Command::SendMessage {
            session_id,
            text,
            images,
            steer,
            idempotency_key,
        } => {
            let idem_key = idempotency_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(|k| format!("send:{link_id}:{session_id}:{k}"));
            if let Some(ref key) = idem_key
                && let Some(cached) = state.idempotency.get(key).await
            {
                return ok(cached);
            }
            match state
                .sessions
                .send_message(&session_id, &text, images, steer)
                .await
            {
                Ok((queued, queue_id)) => {
                    let reply = Reply::MessageAccepted { queued, queue_id };
                    if let Some(key) = idem_key {
                        state.idempotency.put(key, reply.clone()).await;
                    }
                    ok(reply)
                }
                Err(error) => fail(error),
            }
        }
        Command::PromoteQueuedMessage {
            session_id,
            queue_id,
        } => match state
            .sessions
            .promote_queued_message(&session_id, &queue_id)
            .await
        {
            Ok((queued, queue_id)) => ok(Reply::MessageAccepted { queued, queue_id }),
            Err(error) => fail(error),
        },
        Command::CancelQueuedMessage {
            session_id,
            queue_id,
        } => match state
            .sessions
            .cancel_queued_message(&session_id, &queue_id)
            .await
        {
            Ok(()) => ok(Reply::Ok),
            Err(error) => fail(error),
        },
        Command::InterruptSession { session_id } => {
            match state.sessions.interrupt_session(&session_id).await {
                Ok(()) => ok(Reply::Ok),
                Err(error) => fail(error),
            }
        }
        Command::RespondApproval {
            session_id,
            approval_id,
            decision,
        } => match state
            .sessions
            .respond_approval(&session_id, &approval_id, decision)
            .await
        {
            Ok(()) => ok(Reply::Ok),
            Err(error) => fail(error),
        },
        Command::RespondQuestion {
            session_id,
            question_id,
            answer,
        } => match state
            .sessions
            .respond_question(&session_id, &question_id, &answer)
            .await
        {
            Ok(()) => ok(Reply::Ok),
            Err(error) => fail(error),
        },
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
            Ok(session) => ok(Reply::Session(Box::new(session))),
            Err(error) => fail(error),
        },
        Command::SetSessionPermission {
            session_id,
            permission,
        } => match state.sessions.set_permission(&session_id, permission).await {
            Ok(session) => ok(Reply::Session(Box::new(session))),
            Err(error) => fail(error),
        },
        Command::RenameSession { session_id, title } => {
            match state.sessions.rename_session(&session_id, &title).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => fail(error),
            }
        }
        Command::ArchiveSession {
            session_id,
            archived,
        } => match state.sessions.archive_session(&session_id, archived).await {
            Ok(session) => {
                if archived {
                    workspace::cleanup_session_resources(
                        state,
                        &session_id,
                        session.parent_id.is_none(),
                    )
                    .await;
                }
                ok(Reply::Session(Box::new(session)))
            }
            Err(error) => fail(error),
        },
        Command::PinSession { session_id, pinned } => {
            match state.sessions.pin_session(&session_id, pinned).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => fail(error),
            }
        }
        Command::MarkSessionRead { session_id } => {
            match state.sessions.mark_session_read(&session_id).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => fail(error),
            }
        }
        Command::CompactSession { session_id } => {
            match state.sessions.compact_session(&session_id).await {
                Ok(()) => ok(Reply::Ok),
                Err(error) => fail(error),
            }
        }
        Command::ClearSession { session_id } => {
            match state.sessions.clear_session(&session_id).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => fail(error),
            }
        }
        Command::ListProcesses => ok(Reply::Processes {
            processes: state.sessions.list_processes().await,
        }),
        Command::WakeSession { session_id } => {
            match state.sessions.wake_session(&session_id).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => fail(error),
            }
        }
        Command::SleepSession { session_id } => {
            match state.sessions.sleep_session(&session_id).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => fail(error),
            }
        }
        Command::SleepIdleSessions => ok(Reply::Slept {
            count: state.sessions.sleep_idle_sessions().await,
        }),
        Command::SetSessionRoster { session_id, roster } => {
            if !is_admin
                && let Ok(existing) = state.sessions.get_session(&session_id).await
                && existing.permission == PermissionMode::Auto
                && roster.rows.iter().any(|row| row.permission.is_none())
            {
                return fail(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "读写权限 Link 不能在全自动会话中配置继承全自动权限的子会话编组行",
                ));
            }
            match state.sessions.set_session_roster(&session_id, roster).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => fail(error),
            }
        }
        Command::ListExternalMcps => match state.store.list_external_mcps().await {
            Ok(servers) => ok(Reply::ExternalMcps { servers }),
            Err(error) => fail(error),
        },
        Command::SaveExternalMcp { server } => {
            let normalized = match validate_and_normalize_mcp(server) {
                Ok(item) => item,
                Err(error) => return fail(error),
            };
            if let Err(error) = state.store.save_external_mcp(&normalized).await {
                return fail(error);
            }
            if normalized.name.eq_ignore_ascii_case("browser") {
                let managed = normalized.args.first().map(String::as_str) == Some("browser-mcp");
                state
                    .managed_browser_mcp
                    .store(managed, std::sync::atomic::Ordering::Relaxed);
            }
            state.sessions.mark_all_mcp_dirty().await;
            notify_hub(state, HubScope::Mcps).await;
            match state.store.list_external_mcps().await {
                Ok(servers) => ok(Reply::ExternalMcps { servers }),
                Err(error) => fail(error),
            }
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
            if trimmed.eq_ignore_ascii_case("browser") {
                state
                    .managed_browser_mcp
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            }
            state.sessions.mark_all_mcp_dirty().await;
            notify_hub(state, HubScope::Mcps).await;
            match state.store.list_external_mcps().await {
                Ok(servers) => ok(Reply::ExternalMcps { servers }),
                Err(error) => fail(error),
            }
        }
        Command::EventsSince { since_seq, limit } => {
            let limit = limit.unwrap_or(DEFAULT_CATCHUP_LIMIT).clamp(1, 2000);
            match state.store.list_events_since(since_seq, limit).await {
                Ok(events) => match state.store.latest_seq().await {
                    Ok(latest_seq) => ok(Reply::Events { events, latest_seq }),
                    Err(error) => fail(error),
                },
                Err(error) => fail(error),
            }
        }
        Command::SessionUsageRanking { limit, days } => {
            match quotas::session_usage_ranking(state, limit, days).await {
                Ok(items) => ok(Reply::SessionUsageRanking { items }),
                Err(error) => fail(error),
            }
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
        other => workspace::dispatch(state, is_admin, other).await,
    }
}

fn ok(reply: Reply) -> RpcResult {
    RpcResult::Ok(Box::new(reply))
}

fn fail(error: impl Into<ErrorPayload>) -> RpcResult {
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

/// 非管理员 Link 读取设置时剥离中继查询口令，防止窃取 Hub 机密凭据。
fn sanitize_settings_for_write(mut settings: HubSettings) -> HubSettings {
    settings.relay_url = settings
        .relay_url
        .as_deref()
        .map(sanitize_relay_url_for_pairing)
        .filter(|u| !u.is_empty());
    settings
}
