//! 将 `Command` 穷尽分发至 Hub 控制面、会话、网页与工作区处理模块（零 `_ =>` 通配死分支）。

mod hub;
mod session;
mod web;

use std::sync::Arc;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Event, HubScope, Reply, RpcResult};

use crate::gateway::AppState;
use crate::gateway::auth::Principal;
use crate::gateway::settings::SettingsPatch;
use crate::gateway::workspace;
use crate::workspace::{CdpControl, CdpViewport, GitDiffQuery};
use session::SessionOp;

#[cfg(test)]
pub(in crate::gateway) use session::{remember_session_model, spawn_archive};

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
    } else if !matches!(command, C::RedeemPairingCode { .. }) {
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
            relay_url,
            auto_compact,
            browser_mcp_enabled,
            hidden_models,
            pinned_models,
        } => {
            let patch = SettingsPatch {
                name,
                idle_minutes,
                delegated_models,
                relay_url,
                auto_compact,
                browser_mcp_enabled,
                hidden_models,
                pinned_models,
            };
            hub::update_hub_settings(state, patch).await
        }
        C::CreatePairingCode => hub::create_pairing_code(state).await,
        C::RedeemPairingCode { code, link_name } => {
            hub::redeem_pairing_code(state, peer, code, link_name).await
        }
        C::ListLinks => hub::list_links(state).await,
        C::RenameCurrentLink { name } => hub::rename_current_link(state, link_id, name).await,
        C::RevokeLink { link_id: target } => hub::revoke_link(state, link_id, target).await,
        C::ListProviders { force_refresh } => hub::list_providers(state, force_refresh).await,
        C::ProbeProviderQuotas { provider } => hub::probe_provider_quotas(state, provider).await,
        C::ListExternalMcps => hub::list_external_mcps(state).await,
        C::SaveExternalMcp { server } => hub::save_external_mcp(state, server).await,
        C::DeleteExternalMcp { name } => hub::delete_external_mcp(state, name).await,
        C::ReadServerLog { tail_lines } => hub::read_server_log(state, tail_lines).await,

        // `SetFocus` 仅允许由连接主循环按序更新 `FocusRegistry`，禁止经异步 `dispatch` 静默返回 `Ok`。
        C::SetFocus { .. } => Err(ErrorPayload::new(
            ErrorCode::Unsupported,
            "SetFocus 仅允许由连接主循环按序处理",
        )),
        C::ListSessions {
            include_archived,
            query,
        } => session::list_sessions(state, include_archived, query).await,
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
        } => session::switch_session_agent(state, session_id, provider, selection).await,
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
            idempotency_key,
        } => {
            session::send_message(
                state,
                link_id,
                session_id,
                text,
                images,
                (steer, idempotency_key),
            )
            .await
        }
        C::PromoteQueuedMessage {
            session_id,
            queue_id,
        } => session::run_op(state, session_id, SessionOp::PromoteQueue(queue_id)).await,
        C::CancelQueuedMessage {
            session_id,
            queue_id,
        } => session::run_op(state, session_id, SessionOp::CancelQueue(queue_id)).await,
        C::UpdateQueuedMessage {
            session_id,
            queue_id,
            text,
        } => session::run_op(state, session_id, SessionOp::UpdateQueue(queue_id, text)).await,
        C::ResumeQueue { session_id } => {
            session::run_op(state, session_id, SessionOp::ResumeQueue).await
        }
        C::InterruptSession { session_id } => {
            session::run_op(state, session_id, SessionOp::Interrupt(false)).await
        }
        C::InterruptSessionAll { session_id } => {
            session::run_op(state, session_id, SessionOp::Interrupt(true)).await
        }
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
        } => {
            let op = SessionOp::RespondApproval(approval_id, decision, reason);
            session::run_op(state, session_id, op).await
        }
        C::RespondQuestion {
            session_id,
            question_id,
            answer,
        } => {
            let op = SessionOp::RespondQuestion(question_id, answer);
            session::run_op(state, session_id, op).await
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
                session_id,
                model,
                (effort, fast, thinking, context_tier),
            )
            .await
        }
        C::SetSessionPermission {
            session_id,
            permission,
        } => session::run_op(state, session_id, SessionOp::SetPermission(permission)).await,
        C::RenameSession { session_id, title } => {
            session::run_op(state, session_id, SessionOp::Rename(title)).await
        }
        C::ArchiveSession {
            session_id,
            archived,
        } => session::archive_session(state, session_id, archived).await,
        C::PinSession { session_id, pinned } => {
            session::run_op(state, session_id, SessionOp::Pin(pinned)).await
        }
        C::ReorderPinnedSessions { session_ids } => {
            session::reorder_pinned_sessions(state, session_ids).await
        }
        C::MarkSessionRead { session_id } => {
            session::run_op(state, session_id, SessionOp::MarkRead).await
        }
        C::CompactSession { session_id } => {
            session::run_op(state, session_id, SessionOp::Compact).await
        }
        C::ListProcesses => session::list_processes(state).await,
        C::WakeSession { session_id } => session::run_op(state, session_id, SessionOp::Wake).await,
        C::SleepSession { session_id } => {
            session::run_op(state, session_id, SessionOp::Sleep).await
        }

        C::WebBrowserStatus => web::browser_status(state).await,
        C::WebBrowserClose { session_id } => web::browser_close(state, &session_id).await,
        C::WebBrowserEnsure { session_id } => web::browser_ensure(state, &session_id).await,
        C::WebCdpTargets { port, session_id } => web::cdp_targets(state, port, &session_id).await,
        C::WebCdpNewTab {
            port,
            url,
            session_id,
        } => web::cdp_new_tab(state, port, url.as_deref(), &session_id).await,
        C::WebCdpCloseTab {
            port,
            target_id,
            session_id,
        } => web::cdp_close_tab(state, port, &target_id, &session_id).await,
        C::WebCdpAttach {
            session_id,
            tab_id,
            ws_url,
            max_width,
            max_height,
            device_scale_factor,
            mobile,
        } => {
            let vp = CdpViewport::from_request(max_width, max_height, device_scale_factor, mobile);
            web::cdp_attach(state, conn_id, &session_id, &tab_id, &ws_url, vp).await
        }
        C::WebCdpDetach { tab_id } => web::cdp_detach(state, conn_id, &tab_id).await,
        C::WebCdpResize {
            tab_id,
            width,
            height,
            device_scale_factor,
            mobile,
        } => {
            let vp = CdpViewport::from_request(width, height, device_scale_factor, mobile);
            web::cdp_control(state, conn_id, &tab_id, CdpControl::Resize(vp)).await
        }
        C::WebCdpInput { tab_id, input } => {
            web::cdp_control(state, conn_id, &tab_id, CdpControl::Input(input)).await
        }
        C::WebCdpNavigate { tab_id, action } => {
            web::cdp_control(state, conn_id, &tab_id, CdpControl::Navigate(action)).await
        }
        C::WebCdpExtractSelection { tab_id } => {
            web::cdp_extract_selection(state, conn_id, &tab_id).await
        }
        C::WebCdpFrameAck { tab_id, frame_id } => {
            web::cdp_control(state, conn_id, &tab_id, CdpControl::FrameAck { frame_id }).await
        }
        C::WebCdpHandleDialog {
            tab_id,
            accept,
            prompt_text,
        } => web::cdp_handle_dialog(state, conn_id, &tab_id, accept, prompt_text).await,
        C::WebCdpSelectOption {
            tab_id,
            selector_id,
            indices,
        } => web::cdp_select_option(state, conn_id, &tab_id, selector_id, indices).await,
        C::WebCdpSetFileInput {
            tab_id,
            session_id,
            backend_node_id,
            paths,
        } => {
            web::cdp_set_file_input(state, conn_id, &tab_id, &session_id, backend_node_id, paths)
                .await
        }

        C::ListDirs { path } => workspace::list_dirs(state, path.as_deref()).await,
        C::WorkspaceListFiles { session_id, path } => {
            workspace::list_files(state, &session_id, path.as_deref()).await
        }
        C::WorkspaceReadFile { session_id, path } => {
            workspace::read_file(state, &session_id, &path).await
        }
        C::WorkspaceReadFileChunk {
            session_id,
            path,
            offset,
            revision,
        } => {
            workspace::read_file_chunk(state, &session_id, &path, offset, revision.as_deref()).await
        }
        C::WorkspaceSearchFiles { session_id, query } => {
            workspace::search_files(state, &session_id, &query).await
        }
        C::WorkspaceGitGraph {
            session_id,
            limit,
            branch,
            search,
        } => {
            workspace::git_graph(
                state,
                &session_id,
                limit,
                branch.as_deref(),
                search.as_deref(),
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
            let query = GitDiffQuery {
                path: path.as_deref(),
                scope,
                path_in_repo,
                base_sha: base_sha.as_deref(),
                head_sha: head_sha.as_deref(),
            };
            workspace::git_diff(state, &session_id, query).await
        }
        C::WorkspaceGitCommit {
            session_id,
            sha,
            path,
        } => workspace::git_commit(state, &session_id, &sha, path.as_deref()).await,
        C::SessionProcessTree { session_id } => {
            workspace::session_process_tree(state, &session_id).await
        }
        C::KillSessionProcess { session_id, pid } => {
            workspace::kill_session_process(state, &session_id, pid).await
        }
        C::BgTaskList { session_id } => workspace::bg_task_list(state, &session_id).await,
        C::BgTaskLog {
            session_id,
            task_id,
        } => workspace::bg_task_log(state, &session_id, task_id).await,
        C::BgTaskStop {
            session_id,
            task_id,
        } => workspace::bg_task_stop(state, &session_id, &task_id).await,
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

#[cfg(test)]
#[path = "../router_tests.rs"]
mod tests;
