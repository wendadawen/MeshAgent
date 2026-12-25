//! 统一网页与托管浏览器 RPC 处理函数（由 `router/mod.rs` 穷尽匹配后直接分派）。

use std::path::PathBuf;

use mesh_protocol::{ErrorCode, ErrorPayload, Reply};
use uuid::Uuid;

use crate::gateway::AppState;
use crate::workspace::web_dialog::validate_file_input_paths_async;
use crate::workspace::{CdpControl, CdpViewport};

/// 校验发起网页操作的会话仍处于活跃未归档态，并返回 `(owner_id, canonical_session_id)`。
async fn require_active_session(
    state: &AppState,
    session_id: &str,
) -> Result<(String, String), ErrorPayload> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Err(ErrorPayload::new(ErrorCode::InvalidInput, "缺少关联会话"));
    }
    let session = state.sessions.get_session(sid).await?;
    if session.archived {
        return Err(ErrorCode::SessionArchived.into());
    }
    let owner_id = session.parent_id.unwrap_or_else(|| session.id.clone());
    Ok((owner_id, session.id))
}

pub(super) async fn browser_status(state: &AppState) -> Result<Reply, ErrorPayload> {
    Ok(Reply::WebBrowser(
        state.web_preview.browser_status_for_owner(None).await?,
    ))
}

pub(super) async fn browser_close(
    state: &AppState,
    session_id: &str,
) -> Result<Reply, ErrorPayload> {
    let (owner, _) = require_active_session(state, session_id).await?;
    state.web_preview.close_browser_for_owner(&owner).await?;
    Ok(Reply::Ok)
}

pub(super) async fn browser_ensure(
    state: &AppState,
    session_id: &str,
) -> Result<Reply, ErrorPayload> {
    let (owner, _) = require_active_session(state, session_id).await?;
    Ok(Reply::WebBrowser(
        state.web_preview.ensure_browser_for_owner(&owner).await?,
    ))
}

pub(super) async fn cdp_targets(
    state: &AppState,
    port: u16,
    session_id: &str,
) -> Result<Reply, ErrorPayload> {
    let (owner, _) = require_active_session(state, session_id).await?;
    let targets = state
        .web_preview
        .cdp_targets_for_owner(port, &owner)
        .await?;
    Ok(Reply::WebCdpTargets { targets })
}

pub(super) async fn cdp_new_tab(
    state: &AppState,
    port: u16,
    url: Option<&str>,
    session_id: &str,
) -> Result<Reply, ErrorPayload> {
    let (owner, _) = require_active_session(state, session_id).await?;
    let target = state
        .web_preview
        .cdp_new_tab_for_session(port, url, &owner)
        .await?;
    Ok(Reply::WebCdpTarget(target))
}

pub(super) async fn cdp_close_tab(
    state: &AppState,
    port: u16,
    target_id: &str,
    session_id: &str,
) -> Result<Reply, ErrorPayload> {
    let (owner, _) = require_active_session(state, session_id).await?;
    state
        .web_preview
        .cdp_close_tab_for_owner(port, target_id, &owner)
        .await?;
    Ok(Reply::Ok)
}

pub(super) async fn cdp_attach(
    state: &AppState,
    conn_id: Uuid,
    session_id: &str,
    tab_id: &str,
    ws_url: &str,
    viewport: CdpViewport,
) -> Result<Reply, ErrorPayload> {
    let (owner, session_id) = require_active_session(state, session_id).await?;
    state
        .web_preview
        .cdp_attach(conn_id, &owner, &session_id, tab_id, ws_url, viewport)
        .await?;
    Ok(Reply::Ok)
}

pub(super) async fn cdp_handle_dialog(
    state: &AppState,
    conn_id: Uuid,
    tab_id: &str,
    accept: bool,
    prompt_text: Option<String>,
) -> Result<Reply, ErrorPayload> {
    cdp_control(
        state,
        conn_id,
        tab_id,
        CdpControl::HandleDialog {
            accept,
            prompt_text,
        },
    )
    .await
}

pub(super) async fn cdp_select_option(
    state: &AppState,
    conn_id: Uuid,
    tab_id: &str,
    selector_id: String,
    indices: Vec<u32>,
) -> Result<Reply, ErrorPayload> {
    cdp_control(
        state,
        conn_id,
        tab_id,
        CdpControl::SelectOption {
            selector_id,
            indices,
        },
    )
    .await
}

pub(super) async fn cdp_detach(
    state: &AppState,
    conn_id: Uuid,
    tab_id: &str,
) -> Result<Reply, ErrorPayload> {
    state.web_preview.cdp_detach_for_conn(conn_id, tab_id).await;
    Ok(Reply::Ok)
}

pub(super) async fn cdp_control(
    state: &AppState,
    conn_id: Uuid,
    tab_id: &str,
    control: CdpControl,
) -> Result<Reply, ErrorPayload> {
    state
        .web_preview
        .cdp_control(conn_id, tab_id, None, control)
        .await?;
    Ok(Reply::Ok)
}

pub(super) async fn cdp_extract_selection(
    state: &AppState,
    conn_id: Uuid,
    tab_id: &str,
) -> Result<Reply, ErrorPayload> {
    let text = state
        .web_preview
        .cdp_extract_selection_owned(conn_id, tab_id)
        .await?;
    Ok(Reply::WebCdpText { text })
}

pub(super) async fn cdp_set_file_input(
    state: &AppState,
    conn_id: Uuid,
    tab_id: &str,
    session_id: &str,
    backend_node_id: u64,
    paths: Vec<String>,
) -> Result<Reply, ErrorPayload> {
    let (owner, session_id) = require_active_session(state, session_id).await?;
    state
        .web_preview
        .verify_attached_tab(conn_id, tab_id, &session_id)
        .await?;
    let root = state.sessions.session_working_dir(&session_id).await?;
    let data_dir = PathBuf::from(&state.meta.data_dir);
    let safe_paths = validate_file_input_paths_async(root, data_dir, paths, Some(owner)).await?;
    state
        .web_preview
        .cdp_control(
            conn_id,
            tab_id,
            Some(&session_id),
            CdpControl::SetFileInput {
                backend_node_id,
                paths: safe_paths,
            },
        )
        .await?;
    Ok(Reply::Ok)
}
