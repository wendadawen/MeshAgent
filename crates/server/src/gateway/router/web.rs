//! 网页实况增强控制 RPC 路由：人机控制权锁、自适应帧确认与无头弹窗/下拉/文件选择代理。

use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply, RpcResult};

use super::{fail, ok};
use crate::gateway::AppState;
use crate::workspace::web_dialog::validate_file_input_paths;

/// 若指令属于 Phase 5-D1 新增的网页实况增强指令则直接处理，否则原样交回工作区路由。
pub(super) async fn dispatch_if_web(
    state: &AppState,
    command: Command,
) -> Result<RpcResult, Box<Command>> {
    match command {
        Command::WebControlGet { session_id } => {
            if session_id.trim().is_empty() {
                return Ok(fail(ErrorPayload::new(
                    ErrorCode::InvalidInput,
                    "缺少会话 ID",
                )));
            }
            Ok(ok(Reply::WebControl(
                state.web_preview.get_control(&session_id),
            )))
        }
        Command::WebControlSet { session_id, holder } => {
            if let Err(err) = state.sessions.get_session(&session_id).await {
                return Ok(fail(err));
            }
            Ok(ok(Reply::WebControl(
                state.web_preview.set_control(&session_id, holder),
            )))
        }
        Command::WebCdpFrameAck { tab_id, frame_id } => {
            match state.web_preview.cdp_frame_ack(&tab_id, frame_id).await {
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
                .cdp_handle_dialog(&tab_id, accept, prompt_text)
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
                .cdp_select_option(&tab_id, selector_id, indices)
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
            let root = match state.sessions.session_working_dir(&session_id).await {
                Ok(dir) => dir,
                Err(err) => return Ok(fail(err)),
            };
            let safe_paths = match validate_file_input_paths(&root, &paths) {
                Ok(v) => v,
                Err(err) => return Ok(fail(err)),
            };
            match state
                .web_preview
                .cdp_set_file_input(&tab_id, backend_node_id, safe_paths)
                .await
            {
                Ok(()) => Ok(ok(Reply::Ok)),
                Err(err) => Ok(fail(err)),
            }
        }
        Command::WebCdpNewTab {
            port,
            url,
            session_id,
        } => {
            let session = match state.sessions.get_session(&session_id).await {
                Ok(s) => s,
                Err(err) => return Ok(fail(err)),
            };
            if session.archived {
                return Ok(fail(ErrorCode::SessionArchived));
            }
            let owner = session.parent_id.as_deref().unwrap_or(&session.id);
            match state
                .web_preview
                .cdp_new_tab_for_session(port, url.as_deref(), owner)
                .await
            {
                Ok(target) => Ok(ok(Reply::WebCdpTarget(target))),
                Err(err) => Ok(fail(err)),
            }
        }
        other => Err(Box::new(other)),
    }
}
