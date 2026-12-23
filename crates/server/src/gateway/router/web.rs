//! 统一网页与托管浏览器 RPC 路由，非 `Web*` 指令直转工作区路由。

use std::path::PathBuf;

use std::sync::Arc;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply};

use crate::gateway::idempotency::run_detached;
use crate::gateway::{AppState, workspace};
use crate::workspace::web_dialog::validate_file_input_paths_async;
use crate::workspace::{CdpControl, CdpViewport};

/// 校验发起网页操作的会话仍处于活跃未归档态，并返回归一化根 `owner_id = parent_id.unwrap_or(id)`。
async fn require_active_session(
    state: &AppState,
    session_id: &str,
) -> Result<String, ErrorPayload> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Err(ErrorPayload::new(ErrorCode::InvalidInput, "缺少关联会话"));
    }
    let session = state.sessions.get_session(sid).await?;
    if session.archived {
        return Err(ErrorCode::SessionArchived.into());
    }
    Ok(session.parent_id.unwrap_or(session.id))
}

/// 若指令属于 `Web*` 网页/浏览器指令则统一在此处理，否则直转工作区路由。
pub(super) async fn dispatch_or_workspace(
    state: &Arc<AppState>,
    conn_id: uuid::Uuid,
    command: Command,
) -> Result<Reply, ErrorPayload> {
    match command {
        Command::SetFocus {
            session_id,
            active,
            desktop,
        } => {
            state.focus.set(conn_id, session_id, active, desktop);
            Ok(Reply::Ok)
        }
        Command::SearchSessions {
            query,
            include_archived,
            limit,
        } => {
            let hits = state
                .sessions
                .search_sessions(&query, include_archived, limit)
                .await?;
            Ok(Reply::SearchSessions { hits })
        }
        Command::UpdateQueuedMessage {
            session_id,
            queue_id,
            text,
        } => {
            run_detached(state, |s| async move {
                s.sessions
                    .update_queued_message(&session_id, &queue_id, &text)
                    .await?;
                Ok(Reply::Ok)
            })
            .await
        }
        Command::ResumeQueue { session_id } => {
            run_detached(state, |s| async move {
                s.sessions.resume_queue(&session_id).await?;
                Ok(Reply::Ok)
            })
            .await
        }
        Command::WebBrowserStatus => {
            Ok(Reply::WebBrowser(state.web_preview.browser_status().await?))
        }
        Command::WebBrowserClose { session_id } => {
            let owner = require_active_session(state, &session_id).await?;
            state.web_preview.close_browser_for_owner(&owner).await?;
            Ok(Reply::Ok)
        }
        Command::WebBrowserEnsure { session_id } => {
            require_active_session(state, &session_id).await?;
            Ok(Reply::WebBrowser(state.web_preview.ensure_browser().await?))
        }
        Command::WebCdpTargets { port, session_id } => {
            let owner = require_active_session(state, &session_id).await?;
            let targets = state
                .web_preview
                .cdp_targets_for_owner(port, &owner)
                .await?;
            Ok(Reply::WebCdpTargets { targets })
        }
        Command::WebCdpNewTab {
            port,
            url,
            session_id,
        } => {
            let owner = require_active_session(state, &session_id).await?;
            let target = state
                .web_preview
                .cdp_new_tab_for_session(port, url.as_deref(), &owner)
                .await?;
            Ok(Reply::WebCdpTarget(target))
        }
        Command::WebCdpCloseTab {
            port,
            target_id,
            session_id,
        } => {
            let owner = require_active_session(state, &session_id).await?;
            state
                .web_preview
                .cdp_close_tab_for_owner(port, &target_id, &owner)
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebBrowserFocus {
            port,
            target_id,
            session_id,
            action,
        } => {
            let owner = require_active_session(state, &session_id).await?;
            state
                .web_preview
                .focus_browser_tab_for_owner(port, &target_id, &owner, action)
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebCdpAttach {
            session_id,
            tab_id,
            ws_url,
            max_width,
            max_height,
            device_scale_factor,
            mobile,
        } => {
            let owner = require_active_session(state, &session_id).await?;
            let viewport =
                CdpViewport::from_request(max_width, max_height, device_scale_factor, mobile);
            state
                .web_preview
                .cdp_attach(conn_id, &owner, &session_id, &tab_id, &ws_url, viewport)
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebCdpDetach { tab_id } => {
            state
                .web_preview
                .cdp_detach_for_conn(conn_id, &tab_id)
                .await;
            Ok(Reply::Ok)
        }
        Command::WebCdpResize {
            tab_id,
            width,
            height,
            device_scale_factor,
            mobile,
        } => {
            let viewport = CdpViewport::from_request(width, height, device_scale_factor, mobile);
            state
                .web_preview
                .cdp_control(conn_id, &tab_id, None, CdpControl::Resize(viewport))
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebCdpInput { tab_id, input } => {
            state
                .web_preview
                .cdp_control(conn_id, &tab_id, None, CdpControl::Input(input))
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebCdpNavigate { tab_id, action } => {
            state
                .web_preview
                .cdp_control(conn_id, &tab_id, None, CdpControl::Navigate(action))
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebCdpExtractSelection { tab_id } => {
            let text = state
                .web_preview
                .cdp_extract_selection_owned(conn_id, &tab_id)
                .await?;
            Ok(Reply::WebCdpText { text })
        }
        Command::WebControlGet { session_id } => {
            let owner = require_active_session(state, &session_id).await?;
            Ok(Reply::WebControl(state.web_preview.get_control(&owner)))
        }
        Command::WebControlSet { session_id, holder } => {
            let owner = require_active_session(state, &session_id).await?;
            Ok(Reply::WebControl(
                state.web_preview.set_control(&owner, holder),
            ))
        }
        Command::WebCdpFrameAck { tab_id, frame_id } => {
            state
                .web_preview
                .cdp_control(conn_id, &tab_id, None, CdpControl::FrameAck { frame_id })
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebCdpHandleDialog {
            tab_id,
            accept,
            prompt_text,
        } => {
            state
                .web_preview
                .cdp_control(
                    conn_id,
                    &tab_id,
                    None,
                    CdpControl::HandleDialog {
                        accept,
                        prompt_text,
                    },
                )
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebCdpSelectOption {
            tab_id,
            selector_id,
            indices,
        } => {
            state
                .web_preview
                .cdp_control(
                    conn_id,
                    &tab_id,
                    None,
                    CdpControl::SelectOption {
                        selector_id,
                        indices,
                    },
                )
                .await?;
            Ok(Reply::Ok)
        }
        Command::WebCdpSetFileInput {
            tab_id,
            session_id,
            backend_node_id,
            paths,
        } => {
            require_active_session(state, &session_id).await?;
            state
                .web_preview
                .verify_attached_tab(conn_id, &tab_id, &session_id)
                .await?;
            let root = state.sessions.session_working_dir(&session_id).await?;
            let data_dir = PathBuf::from(&state.meta.data_dir);
            let safe_paths = validate_file_input_paths_async(root, data_dir, paths).await?;
            state
                .web_preview
                .cdp_control(
                    conn_id,
                    &tab_id,
                    Some(&session_id),
                    CdpControl::SetFileInput {
                        backend_node_id,
                        paths: safe_paths,
                    },
                )
                .await?;
            Ok(Reply::Ok)
        }
        other => Box::pin(workspace::dispatch(state, other)).await,
    }
}
