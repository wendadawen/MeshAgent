//! 将 `Command` 分发到会话、目录、厂商、鉴权与存储。

use mesh_protocol::{Command, ErrorPayload, LinkInfo, Reply, RpcResult};

use crate::gateway::AppState;
use crate::gateway::auth::{self, AuthError, Principal};
use crate::gateway::settings::{self, SettingsError};
use crate::gateway::stream::DEFAULT_CATCHUP_LIMIT;
use crate::sessions::SessionError;
use crate::storage::StoreError;
use crate::workspace::WorkspaceError;

/// 按身份分发一条指令。未配对连接只能兑换配对码。
pub(crate) async fn dispatch(
    state: &AppState,
    principal: Option<&Principal>,
    command: Command,
) -> RpcResult {
    if let Some(principal) = principal {
        if let Err(payload) = auth::authorize(principal, &command) {
            return RpcResult::Err(payload);
        }
    } else if !matches!(command, Command::RedeemPairingCode { .. }) {
        return err("unauthorized", "未配对的 Link 仅允许兑换配对码");
    }
    let link_id = principal.map_or("", |p| p.link_id.as_str());
    match command {
        Command::Ping => ok(Reply::Pong {
            server_time: chrono::Utc::now().timestamp_millis(),
        }),
        Command::ServerInfo => ok(Reply::ServerInfo(state.server_info().await)),
        Command::GetHubSettings => ok(Reply::HubSettings(state.settings.get().await)),
        Command::UpdateHubSettings { name, idle_minutes } => {
            match settings::apply(state, name, idle_minutes).await {
                Ok(settings) => ok(Reply::HubSettings(settings)),
                Err(SettingsError::Invalid(message)) => err("invalid_input", message),
                Err(SettingsError::Storage(error)) => store_err(error),
            }
        }
        Command::CreatePairingCode { level } => {
            let hub_name = state.settings.get().await.name;
            match state
                .auth
                .create_pairing_code(level, &hub_name, &state.lan_addrs)
                .await
            {
                Ok((code, expires_at)) => ok(Reply::PairingCode { code, expires_at }),
                Err(error) => auth_err(error),
            }
        }
        Command::RedeemPairingCode { code, link_name } => {
            match state.auth.redeem_pairing_code(&code, &link_name).await {
                Ok((link, token)) => ok(Reply::Paired { link, token }),
                Err(error) => auth_err(error),
            }
        }
        Command::ListLinks => match state.auth.list_links().await {
            Ok(links) => ok(Reply::Links { links }),
            Err(error) => auth_err(error),
        },
        Command::CurrentLink => link_reply(state.auth.link(link_id).await),
        Command::RenameCurrentLink { name } => {
            link_reply(state.auth.rename_link(link_id, &name).await)
        }
        Command::StopHub => {
            state.stop_request.notify_one();
            ok(Reply::Ok)
        }
        Command::RevokeLink { link_id } => match state.auth.revoke_link(&link_id).await {
            Ok(true) => ok(Reply::Ok),
            Ok(false) => err("not_found", format!("Link 不存在: {link_id}")),
            Err(error) => auth_err(error),
        },
        Command::ListProviders => ok(Reply::Providers {
            providers: state.providers.probe_all().await,
        }),
        Command::ListDirs { path } => match state.fs.list_dirs(path.as_deref()).await {
            Ok(listing) => ok(Reply::Dirs {
                current: listing.current,
                parent: listing.parent,
                entries: listing.entries,
            }),
            Err(error) => workspace_err(error),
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
            Err(error) => session_err(error),
        },
        Command::CreateSession {
            provider,
            model,
            effort,
            fast,
            cwd,
            title,
            permission,
        } => match state
            .sessions
            .create_session(provider, model, effort, fast, cwd, title, permission)
            .await
        {
            Ok(session) => ok(Reply::Session(Box::new(session))),
            Err(error) => session_err(error),
        },
        Command::GetSession { session_id } => {
            match state.sessions.get_session_detail(&session_id).await {
                Ok(detail) => ok(Reply::SessionDetail {
                    session: Box::new(detail.session),
                    events: detail.events,
                    queue: detail.queue,
                    pending_approvals: detail.pending_approvals,
                    pending_questions: detail.pending_questions,
                }),
                Err(error) => session_err(error),
            }
        }
        Command::SendMessage {
            session_id,
            text,
            images,
            steer,
        } => match state
            .sessions
            .send_message(&session_id, &text, images, steer)
            .await
        {
            Ok((queued, queue_id)) => ok(Reply::MessageAccepted { queued, queue_id }),
            Err(error) => session_err(error),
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
            Err(error) => session_err(error),
        },
        Command::InterruptSession { session_id } => {
            match state.sessions.interrupt_session(&session_id).await {
                Ok(()) => ok(Reply::Ok),
                Err(error) => session_err(error),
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
            Err(error) => session_err(error),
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
            Err(error) => session_err(error),
        },
        Command::SetSessionModel {
            session_id,
            model,
            effort,
            fast,
        } => match state
            .sessions
            .set_model(&session_id, &model, effort, fast)
            .await
        {
            Ok(session) => ok(Reply::Session(Box::new(session))),
            Err(error) => session_err(error),
        },
        Command::SetSessionPermission {
            session_id,
            permission,
        } => match state.sessions.set_permission(&session_id, permission).await {
            Ok(session) => ok(Reply::Session(Box::new(session))),
            Err(error) => session_err(error),
        },
        Command::RenameSession { session_id, title } => {
            match state.sessions.rename_session(&session_id, &title).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => session_err(error),
            }
        }
        Command::ArchiveSession {
            session_id,
            archived,
        } => match state.sessions.archive_session(&session_id, archived).await {
            Ok(session) => ok(Reply::Session(Box::new(session))),
            Err(error) => session_err(error),
        },
        Command::CompactSession { session_id } => {
            match state.sessions.compact_session(&session_id).await {
                Ok(()) => ok(Reply::Ok),
                Err(error) => session_err(error),
            }
        }
        Command::ClearSession { session_id } => {
            match state.sessions.clear_session(&session_id).await {
                Ok(session) => ok(Reply::Session(Box::new(session))),
                Err(error) => session_err(error),
            }
        }
        Command::ListSlashCommands { session_id } => {
            match state.sessions.list_slash_commands(&session_id).await {
                Ok(commands) => ok(Reply::SlashCommands { commands }),
                Err(error) => session_err(error),
            }
        }
        Command::EventsSince { since_seq, limit } => {
            let limit = limit.unwrap_or(DEFAULT_CATCHUP_LIMIT);
            match state.store.list_events_since(since_seq, limit).await {
                Ok(events) => match state.store.latest_seq().await {
                    Ok(latest_seq) => ok(Reply::Events { events, latest_seq }),
                    Err(error) => store_err(error),
                },
                Err(error) => store_err(error),
            }
        }
    }
}

fn ok(reply: Reply) -> RpcResult {
    RpcResult::Ok(Box::new(reply))
}

fn err(code: &str, message: impl Into<String>) -> RpcResult {
    RpcResult::Err(ErrorPayload::new(code, message))
}

fn session_err(error: SessionError) -> RpcResult {
    let (code, message) = match error {
        SessionError::NotFound(message) => ("not_found", message),
        SessionError::Provider(message) => ("provider_unavailable", message),
        SessionError::Storage(message) => ("storage", message),
        SessionError::InvalidInput(message) => ("invalid_input", message),
    };
    err(code, message)
}

fn auth_err(error: AuthError) -> RpcResult {
    let code = match &error {
        AuthError::Invalid(_) => "invalid_input",
        AuthError::Unauthorized(_) => "unauthorized",
        AuthError::LastAdmin => "last_admin",
        AuthError::Storage(_) => "storage",
    };
    err(code, error.to_string())
}

fn link_reply(result: Result<LinkInfo, AuthError>) -> RpcResult {
    match result {
        Ok(link) => ok(Reply::Link(link)),
        Err(error) => auth_err(error),
    }
}

fn workspace_err(error: WorkspaceError) -> RpcResult {
    let (code, message) = match error {
        WorkspaceError::InvalidPath(message) => ("invalid_input", message),
        WorkspaceError::Io(message) | WorkspaceError::Git(message) => ("workspace", message),
        WorkspaceError::Unsupported(message) => ("unsupported", message),
    };
    err(code, message)
}

fn store_err(error: StoreError) -> RpcResult {
    err("storage", error.to_string())
}
