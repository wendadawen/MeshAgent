//! 统一网页与托管浏览器 RPC 路由：
//! 合并浏览器启停、标签管理、实况附着、控制权锁、自适应帧确认与无头弹窗/下拉/文件选择代理；
//! 全量 `Web*` 入口统一经 `require_active_session` 校验活跃并归一化到根 `owner_id`，
//! 归属与连接隔离完全下沉至 `WebPreviewManager` 的 `(conn_id, tab_id)` 键空间。

use std::path::PathBuf;

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, RpcResult};

use super::{fail, ok};
use crate::gateway::AppState;
use crate::workspace::CdpViewport;
use crate::workspace::web_dialog::validate_file_input_paths_async;

/// 校验发起网页操作的会话仍处于活跃未归档态，并返回归一化根 `owner_id = parent_id.unwrap_or(id)`。
async fn require_active_session(
    state: &AppState,
    session_id: &str,
) -> Result<String, ErrorPayload> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Err(ErrorPayload::new(ErrorCode::InvalidInput, "缺少关联会话"));
    }
    let session = state
        .sessions
        .get_session(sid)
        .await
        .map_err(ErrorPayload::from)?;
    if session.archived {
        return Err(ErrorCode::SessionArchived.into());
    }
    Ok(session.parent_id.unwrap_or(session.id))
}

/// 若指令属于 `Web*` 网页/浏览器指令则统一在此处理，否则原样交回工作区路由。
pub(super) async fn dispatch_if_web(
    state: &AppState,
    conn_id: uuid::Uuid,
    command: Command,
) -> Result<RpcResult, Box<Command>> {
    match command {
        Command::WebBrowserStatus => Ok(ok(Reply::WebBrowser(
            state.web_preview.browser_status().await,
        ))),
        Command::WebBrowserClose { session_id } => {
            let owner = match require_active_session(state, &session_id).await {
                Ok(owner) => owner,
                Err(err) => return Ok(fail(err)),
            };
            match state.web_preview.close_browser_for_owner(&owner).await {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebBrowserEnsure { session_id } => {
            if let Err(err) = require_active_session(state, &session_id).await {
                return Ok(fail(err));
            }
            match state.web_preview.ensure_browser().await {
                Ok(info) => Ok(ok(Reply::WebBrowser(info))),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpTargets { port, session_id } => {
            let owner = match require_active_session(state, &session_id).await {
                Ok(owner) => owner,
                Err(err) => return Ok(fail(err)),
            };
            match state.web_preview.cdp_targets_for_owner(port, &owner).await {
                Ok(targets) => Ok(ok(Reply::WebCdpTargets { targets })),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpNewTab {
            port,
            url,
            session_id,
        } => {
            let owner = match require_active_session(state, &session_id).await {
                Ok(owner) => owner,
                Err(err) => return Ok(fail(err)),
            };
            match state
                .web_preview
                .cdp_new_tab_for_session(port, url.as_deref(), &owner)
                .await
            {
                Ok(target) => Ok(ok(Reply::WebCdpTarget(target))),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpCloseTab {
            port,
            target_id,
            session_id,
        } => {
            let owner = match require_active_session(state, &session_id).await {
                Ok(owner) => owner,
                Err(err) => return Ok(fail(err)),
            };
            match state
                .web_preview
                .cdp_close_tab_for_owner(port, &target_id, &owner)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebBrowserFocus {
            port,
            target_id,
            session_id,
            action,
        } => {
            let owner = match require_active_session(state, &session_id).await {
                Ok(owner) => owner,
                Err(err) => return Ok(fail(err)),
            };
            match state
                .web_preview
                .focus_browser_tab_for_owner(port, &target_id, &owner, action)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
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
            let owner = match require_active_session(state, &session_id).await {
                Ok(owner) => owner,
                Err(err) => return Ok(fail(err)),
            };
            let viewport =
                CdpViewport::from_request(max_width, max_height, device_scale_factor, mobile);
            match state
                .web_preview
                .cdp_attach(conn_id, &owner, &session_id, &tab_id, &ws_url, viewport)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpDetach { tab_id } => {
            state
                .web_preview
                .cdp_detach_for_conn(conn_id, &tab_id)
                .await;
            Ok(ok(Reply::Ok))
        }
        Command::WebCdpResize {
            tab_id,
            width,
            height,
            device_scale_factor,
            mobile,
        } => {
            let viewport = CdpViewport::from_request(width, height, device_scale_factor, mobile);
            match state
                .web_preview
                .cdp_resize_owned(conn_id, &tab_id, viewport)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpInput { tab_id, input } => {
            match state
                .web_preview
                .cdp_input_owned(conn_id, &tab_id, input)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpNavigate { tab_id, action } => {
            match state
                .web_preview
                .cdp_navigate_owned(conn_id, &tab_id, action)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpExtractSelection { tab_id } => {
            match state
                .web_preview
                .cdp_extract_selection_owned(conn_id, &tab_id)
                .await
            {
                Ok(text) => Ok(ok(Reply::WebCdpText { text })),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebControlGet { session_id } => {
            let owner = match require_active_session(state, &session_id).await {
                Ok(owner) => owner,
                Err(err) => return Ok(fail(err)),
            };
            Ok(ok(Reply::WebControl(state.web_preview.get_control(&owner))))
        }
        Command::WebControlSet { session_id, holder } => {
            let owner = match require_active_session(state, &session_id).await {
                Ok(owner) => owner,
                Err(err) => return Ok(fail(err)),
            };
            Ok(ok(Reply::WebControl(
                state.web_preview.set_control(&owner, holder),
            )))
        }
        Command::WebCdpFrameAck { tab_id, frame_id } => {
            match state
                .web_preview
                .cdp_frame_ack_owned(conn_id, &tab_id, frame_id)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpHandleDialog {
            tab_id,
            accept,
            prompt_text,
        } => {
            match state
                .web_preview
                .cdp_handle_dialog_owned(conn_id, &tab_id, accept, prompt_text)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpSelectOption {
            tab_id,
            selector_id,
            indices,
        } => {
            match state
                .web_preview
                .cdp_select_option_owned(conn_id, &tab_id, selector_id, indices)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpSetFileInput {
            tab_id,
            session_id,
            backend_node_id,
            paths,
        } => {
            if let Err(err) = require_active_session(state, &session_id).await {
                return Ok(fail(err));
            }
            if let Err(err) = state
                .web_preview
                .verify_attached_tab(conn_id, &tab_id, &session_id)
                .await
            {
                return Ok(fail(err));
            }
            let root = match state.sessions.session_working_dir(&session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            let data_dir = PathBuf::from(&state.meta.data_dir);
            let safe_paths = match validate_file_input_paths_async(root, data_dir, paths).await {
                Ok(v) => v,
                Err(err) => return Ok(fail(err)),
            };
            match state
                .web_preview
                .cdp_set_file_input_owned(
                    conn_id,
                    &session_id,
                    &tab_id,
                    backend_node_id,
                    safe_paths,
                )
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        other => Err(Box::new(other)),
    }
}
