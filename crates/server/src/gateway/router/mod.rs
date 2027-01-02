//! 将 `Command` 穷尽分发至 Hub 控制面、会话、网页与工作区处理模块（零 `_ =>` 通配死分支）。

mod hub;
mod hub_storage;
mod session;
mod web;

use std::net::SocketAddr;
use std::sync::Arc;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Event, HubScope, Reply, RpcResult, Session};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::idempotency::run_detached;
use crate::gateway::settings::SettingsPatch;
use crate::gateway::workspace;
use crate::workspace::GitDiffQuery;
use session::SessionOp;

pub(super) const MAX_ID_LEN: usize = 128;

/// 统一校验协议标识符（非空、长度有界、无控制字符/BiDi/零宽），避免各路由错误码分裂或放大 NotFound 回显。
pub(in crate::gateway) fn validate_id<'a>(
    raw: &'a str,
    label: &str,
) -> Result<&'a str, ErrorPayload> {
    // 先在原始字符串上校验长度与非法字符，防止超长空白填充或 C1/BiDi/CRLF 绕过校验。
    if raw.len() > MAX_ID_LEN {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("{label}长度超过 {MAX_ID_LEN} 字节上限"),
        ));
    }
    if crate::gateway::auth::has_forbidden_name_char(raw) {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("{label}包含非法控制字符或双向文本控制符"),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ErrorPayload::new(
            ErrorCode::InvalidInput,
            format!("{label}不能为空"),
        ));
    }
    Ok(trimmed)
}

/// 校验目标会话存在且未归档，统一拦截已归档会话上的写操作与目录落盘操作。
pub(super) async fn require_active_session(
    state: &AppState,
    session_id: &str,
) -> Result<Session, ErrorPayload> {
    let sid = validate_id(session_id, "会话 ID")?;
    let session = state.sessions.get_session(sid).await?;
    if session.archived {
        return Err(ErrorCode::SessionArchived.into());
    }
    Ok(session)
}

#[cfg(test)]
pub(in crate::gateway) use session::{remember_session_model, spawn_archive};
pub(in crate::gateway) use web::schedule_desktop_browser_unregister;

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
    use Command as C;

    let current_link = if let Some(principal) = principal {
        // 不信任握手时的快照，已撤销连接上的后续指令必须失败。
        Some(state.auth.link(&principal.link_id).await?)
    } else if !matches!(
        command,
        C::RedeemPairingCode { .. } | C::PairLocalHost { .. }
    ) {
        return Err(ErrorCode::Unauthorized.into());
    } else {
        None
    };
    let link_id = current_link.as_ref().map_or("", |info| info.id.as_str());
    match command {
        // 鉴权通过后由连接层在响应写出时发出停机通知。
        C::StopHub => Ok(Reply::Ok),
        C::GetHubSettings => hub::get_hub_settings(state).await,
        C::UpdateHubSettings {
            name,
            idle_minutes,
            delegated_models,
            max_running_children,
            relay_url,
            auto_compact,
            claude_cache_ttl,
            browser_mcp_enabled,
            hidden_models,
            pinned_models,
        } => {
            let patch = SettingsPatch {
                name,
                idle_minutes,
                delegated_models,
                max_running_children,
                relay_url,
                auto_compact,
                claude_cache_ttl,
                browser_mcp_enabled,
                hidden_models,
                pinned_models,
            };
            hub::update_hub_settings(state, link_id, patch).await
        }
        C::CreatePairingCode => hub::create_pairing_code(state, link_id).await,
        C::RedeemPairingCode { code, link_name } => {
            if current_link.is_some() {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "已配对连接不能兑换配对码",
                ));
            }
            hub::redeem_pairing_code(state, peer, code, link_name).await
        }
        C::PairLocalHost { secret, link_name } => {
            if current_link.is_some() {
                return Err(ErrorPayload::new(
                    ErrorCode::Forbidden,
                    "已配对连接不能重复执行本机配对",
                ));
            }
            pair_local_host(state, peer, secret, link_name).await
        }
        C::ListLinks => hub::list_links(state).await,
        C::RenameCurrentLink { name } => hub::rename_current_link(state, link_id, name).await,
        C::RevokeLink { link_id: target } => hub::revoke_link(state, link_id, target).await,
        C::ListProviders { force_refresh } => hub::list_providers(state, force_refresh).await,
        C::ProbeProviderQuotas { provider } => hub::probe_provider_quotas(state, provider).await,
        C::ListExternalMcps => hub::list_external_mcps(state).await,
        C::SaveExternalMcp {
            server,
            previous_name,
        } => hub::save_external_mcp(state, link_id, server, previous_name).await,
        C::DeleteExternalMcp { name } => hub::delete_external_mcp(state, link_id, name).await,
        C::ReadServerLog { tail_lines } => hub::read_server_log(state, tail_lines).await,
        C::GetHubStorage => hub_storage::get_hub_storage(state).await,
        C::CleanupHubStorage => hub_storage::cleanup_hub_storage(state, link_id).await,

        // `SetFocus` 仅允许由连接主循环按序更新 `FocusRegistry`，禁止经异步 `dispatch` 静默返回 `Ok`。
        C::SetFocus { .. } => Err(ErrorPayload::new(
            ErrorCode::Unsupported,
            "SetFocus 仅允许由连接主循环按序处理",
        )),
        C::ListSessions { include_archived } => {
            session::list_sessions(state, include_archived).await
        }
        C::SearchSessions {
            query,
            include_archived,
            limit,
        } => session::search_sessions(state, query, include_archived, limit).await,
        C::CreateSession {
            provider,
            selection,
            cwd,
            title,
            permission,
            idempotency_key,
        } => {
            session::create_session(
                state,
                link_id,
                provider,
                selection,
                (cwd, title, permission, idempotency_key),
            )
            .await
        }
        C::SwitchSessionAgent {
            session_id,
            provider,
            selection,
        } => session::switch_session_agent(state, link_id, session_id, provider, selection).await,
        C::ListPending => session::list_pending(state).await,
        C::GetCollabSnapshot { parent_id } => session::get_collab_snapshot(state, parent_id).await,
        C::GetSession { session_id, limit } => session::get_session(state, session_id, limit).await,
        C::GetSessionHistory {
            session_id,
            before_seq,
            limit,
        } => session::get_session_history(state, session_id, before_seq, limit).await,
        C::SendMessage {
            session_id,
            text,
            images,
            steer,
            turn_id,
            idempotency_key,
        } => {
            session::send_message(
                state,
                link_id,
                session_id,
                text,
                images,
                (steer, turn_id, idempotency_key),
            )
            .await
        }
        C::PromoteQueuedMessage {
            session_id,
            queue_id,
            idempotency_key,
        } => {
            let op = SessionOp::PromoteQueue(queue_id);
            session::run_keyed_op(state, link_id, session_id, op, idempotency_key).await
        }
        C::CancelQueuedMessage {
            session_id,
            queue_id,
            idempotency_key,
        } => {
            let op = SessionOp::CancelQueue(queue_id);
            session::run_keyed_op(state, link_id, session_id, op, idempotency_key).await
        }
        C::UpdateQueuedMessage {
            session_id,
            queue_id,
            text,
        } => {
            session::run_op(
                state,
                link_id,
                session_id,
                SessionOp::UpdateQueue(queue_id, text),
            )
            .await
        }
        C::ResumeQueue { session_id } => {
            session::run_op(state, link_id, session_id, SessionOp::ResumeQueue).await
        }
        C::InterruptSession {
            session_id,
            turn_id,
        } => session::run_op(state, link_id, session_id, SessionOp::Interrupt(turn_id)).await,
        C::GetCollabTurnEvents {
            parent_id,
            child_id,
            turn_id,
            after_seq,
            limit,
        } => {
            session::get_collab_turn_events(state, parent_id, child_id, turn_id, after_seq, limit)
                .await
        }
        C::RespondApproval {
            session_id,
            approval_id,
            decision,
            reason,
            idempotency_key,
        } => {
            let op = SessionOp::RespondApproval(approval_id, decision, reason);
            session::run_keyed_op(state, link_id, session_id, op, idempotency_key).await
        }
        C::RespondQuestion {
            session_id,
            question_id,
            answer,
            idempotency_key,
        } => {
            let op = SessionOp::RespondQuestion(question_id, answer);
            session::run_keyed_op(state, link_id, session_id, op, idempotency_key).await
        }
        C::SetSessionModel {
            session_id,
            model,
            effort,
            fast,
            thinking,
            context_tier,
        } => {
            session::set_session_model(
                state,
                link_id,
                session_id,
                model,
                (effort, fast, thinking, context_tier),
            )
            .await
        }
        C::SetSessionPermission {
            session_id,
            permission,
        } => {
            session::run_op(
                state,
                link_id,
                session_id,
                SessionOp::SetPermission(permission),
            )
            .await
        }
        C::RenameSession { session_id, title } => {
            session::run_op(state, link_id, session_id, SessionOp::Rename(title)).await
        }
        C::ArchiveSession {
            session_id,
            archived,
        } => session::archive_session(state, link_id, session_id, archived).await,
        C::PinSession { session_id, pinned } => {
            session::run_op(state, link_id, session_id, SessionOp::Pin(pinned)).await
        }
        C::ReorderPinnedSessions { session_ids } => {
            session::reorder_pinned_sessions(state, link_id, session_ids).await
        }
        C::MarkSessionRead {
            session_id,
            updated_at,
        } => session::run_op(state, link_id, session_id, SessionOp::MarkRead(updated_at)).await,
        C::CompactSession { session_id } => {
            session::run_op(state, link_id, session_id, SessionOp::Compact).await
        }
        C::ListProcesses => session::list_processes(state).await,
        C::WakeSession { session_id } => {
            session::run_op(state, link_id, session_id, SessionOp::Wake).await
        }
        C::SleepSession { session_id } => {
            session::run_op(state, link_id, session_id, SessionOp::Sleep).await
        }

        C::RegisterDesktopBrowser { port, token } => {
            web::register_desktop_browser(state, conn_id, link_id, peer, port, token).await
        }
        C::WebRemoteSnapshot {
            session_id,
            tab_id,
            max_width,
            quality,
        } => {
            let active = require_active_session(state, &session_id).await?;
            let owner_id = active.parent_id.as_deref().unwrap_or(&active.id);
            web::web_remote_snapshot(state, owner_id, tab_id.as_deref(), max_width, quality).await
        }

        C::ListDirs { path, after } => workspace::list_dirs(state, path.as_deref(), after).await,
        C::WorkspaceListFiles {
            session_id,
            path,
            after,
        } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::list_files(state, &active.id, path.as_deref(), after).await
        }
        C::WorkspaceReadFile { session_id, path } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::read_file(state, &active.id, &path).await
        }
        C::WorkspaceReadFileChunk {
            session_id,
            path,
            offset,
            revision,
        } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::read_file_chunk(state, &active.id, &path, offset, revision.as_deref()).await
        }
        C::WorkspaceReadLines {
            session_id,
            path,
            path_in_repo,
            rev,
            start,
        } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::read_lines(
                state,
                &active.id,
                &path,
                path_in_repo,
                rev.as_deref(),
                start,
            )
            .await
        }
        C::WorkspaceSearchFiles { session_id, query } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::search_files(state, &active.id, &query, conn_id).await
        }
        C::WorkspaceGitGraph {
            session_id,
            limit,
            branch,
            search,
            base_ref,
        } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::git_graph(
                state,
                &active.id,
                limit,
                branch.as_deref(),
                search.as_deref(),
                base_ref.as_deref(),
            )
            .await
        }
        C::WorkspaceGitDiff {
            session_id,
            path,
            scope,
            path_in_repo,
            base_sha,
            head_sha,
        } => {
            let active = require_active_session(state, &session_id).await?;
            let query = GitDiffQuery {
                path: path.as_deref(),
                scope,
                path_in_repo,
                base_sha: base_sha.as_deref(),
                head_sha: head_sha.as_deref(),
            };
            workspace::git_diff(state, &active.id, query).await
        }
        C::WorkspaceGitCommit {
            session_id,
            sha,
            path,
        } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::git_commit(state, &active.id, &sha, path.as_deref()).await
        }
        C::WorkspaceGitCompare {
            session_id,
            base_ref,
            path,
            include_diff,
        } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::git_compare(
                state,
                &active.id,
                base_ref.as_deref(),
                path.as_deref(),
                include_diff,
            )
            .await
        }
        C::SessionProcessTree { session_id } => {
            let sid = validate_id(&session_id, "会话 ID")?;
            workspace::session_process_tree(state, sid).await
        }
        C::KillSessionProcess { session_id, pid } => {
            let active = require_active_session(state, &session_id).await?;
            workspace::kill_session_process(state, &active.id, pid).await
        }
        C::BgTaskList { session_id } => {
            let sid = validate_id(&session_id, "会话 ID")?;
            workspace::bg_task_list(state, sid).await
        }
        C::BgTaskLog {
            session_id,
            task_id,
        } => {
            let sid = validate_id(&session_id, "会话 ID")?;
            let tid = validate_id(&task_id, "任务 ID")?;
            workspace::bg_task_log(state, sid, tid.to_owned()).await
        }
        C::BgTaskStop {
            session_id,
            task_id,
        } => {
            let active = require_active_session(state, &session_id).await?;
            let tid = validate_id(&task_id, "任务 ID")?;
            workspace::bg_task_stop(state, &active.id, tid).await
        }
    }
}

/// 仅允许真实回环 TCP 地址（IPv4 `127.0.0.0/8`、IPv6 `::1` 及映射为 IPv4 回环的 `::ffff:127.x.x.x`）。
/// 任何局域网地址、公网地址、`relay:...` 标识或非法字符串一律拒绝。
fn is_loopback_peer(peer: &str) -> bool {
    #[cfg(test)]
    if peer == "local" {
        return true;
    }
    peer.parse::<SocketAddr>()
        .is_ok_and(|addr| addr.ip().to_canonical().is_loopback())
}

async fn pair_local_host(
    state: &Arc<AppState>,
    peer: &str,
    secret: String,
    link_name: String,
) -> Result<Reply, ErrorPayload> {
    if !is_loopback_peer(peer) {
        return Err(ErrorPayload::new(
            ErrorCode::Forbidden,
            "本机一键配对仅允许回环连接",
        ));
    }
    let peer = peer.to_owned();
    run_detached(state, |s| async move {
        let (_link, token) = s
            .auth
            .redeem_local_secret(&peer, &secret, &link_name)
            .await?;
        Ok(Reply::Paired { token })
    })
    .await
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

#[cfg(test)]
mod fixes_tests;
#[cfg(test)]
#[path = "../router_tests.rs"]
mod tests;
