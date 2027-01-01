//! Electron 主进程与 `mesh-desktop-core` 间的 NDJSON stdio 强类型 RPC 分发器（`RawValue` 零 DOM 编解码）。

use std::sync::Arc;

use mesh_connector::HubNetworkPatch;
use mesh_protocol::{Command, ErrorCode, ErrorPayload};
use mesh_updater::SetUpdateConfigInput;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};

use crate::commands::{
    DesktopState, HostEvent, device_name, mesh_fetch_html_preview, mesh_local_hub_node_id,
    mesh_local_hub_status, mesh_open_external, mesh_open_local_path, mesh_start_local_hub,
};
use crate::editor::mesh_open_workspace_editor;
use crate::local_pair::mesh_pair_local_hub;
use crate::notify::NotifyTarget;
use crate::updater::InstallOptions;

fn lock_window_guard(state: &DesktopState) -> std::sync::MutexGuard<'_, u64> {
    state
        .window_guard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 按接收顺序预处理的 RPC：窗口就绪/重置/预览与保存代际捕获同步落地，避免 `tokio::spawn` 乱序覆盖新页面状态。
pub enum PreparedRpc {
    Immediate(OutboundFrame),
    ResetFileSaves { id: u64, reset_gen: u64 },
    BeginSave { req: RpcRequest, save_epoch: u64 },
    Spawn(RpcRequest),
}

pub fn begin_window_reset(state: &DesktopState) -> u64 {
    let mut epoch = lock_window_guard(state);
    *epoch = epoch.wrapping_add(1);
    state.notify.mark_not_ready();
    state.html_preview.clear();
    state.file_saves.bump_generation()
}

pub async fn finish_window_reset(state: &DesktopState, reset_gen: u64) {
    state.file_saves.abort_before_generation(reset_gen).await;
}

fn parse_params<T: for<'de> Deserialize<'de>>(
    params: Option<Box<RawValue>>,
) -> Result<T, ErrorPayload> {
    let raw = params.as_deref().map_or("{}", |r| {
        let s = r.get().trim();
        if s.is_empty() || s == "null" { "{}" } else { s }
    });
    serde_json::from_str(raw)
        .map_err(|err| ErrorPayload::new(ErrorCode::InvalidInput, format!("指令参数无效: {err}")))
}

fn to_raw<T: Serialize>(value: T) -> Result<Box<RawValue>, ErrorPayload> {
    to_raw_value(&value)
        .map_err(|err| ErrorPayload::new(ErrorCode::Unknown, format!("响应序列化失败: {err}")))
}

fn raw_null() -> Result<Box<RawValue>, ErrorPayload> {
    to_raw(())
}

macro_rules! parse_fields {
    ($params:expr, { $($(#[$meta:meta])* $field:ident : $ty:ty),* $(,)? }) => {{
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Fields {
            $($(#[$meta])* $field: $ty,)*
        }
        parse_params::<Fields>($params)
    }};
}

pub async fn dispatch_begin_save(
    state: Arc<DesktopState>,
    req: RpcRequest,
    save_epoch: u64,
) -> OutboundFrame {
    let id = req.id;
    let out = match parse_fields!(req.params, { file_name: String }) {
        Ok(p) => state
            .file_saves
            .begin_save_in_dir_with_epoch(
                state.config.downloads_dir.clone(),
                p.file_name,
                save_epoch,
            )
            .await
            .and_then(to_raw),
        Err(err) => Err(err),
    };
    OutboundFrame::from_result(id, out)
}

fn take_pending_notification_sync(state: &DesktopState) -> Option<NotifyTarget> {
    let _epoch = lock_window_guard(state);
    state.notify.take_pending()
}

fn register_html_preview_sync(
    state: &DesktopState,
    html: String,
) -> Result<Box<RawValue>, ErrorPayload> {
    let _epoch = lock_window_guard(state);
    let handle = state
        .html_preview
        .register(html)
        .map_err(|detail| ErrorPayload::new(ErrorCode::InvalidInput, detail))?;
    to_raw(handle)
}

fn revoke_html_preview_sync(state: &DesktopState, id: &str) {
    let _epoch = lock_window_guard(state);
    state.html_preview.revoke(id);
}

/// 在读取 `stdin` 后立即按到达顺序完成窗口生命周期状态切换，仅把慢 I/O 与普通 RPC 交给并发任务。
pub fn prepare_rpc(state: &DesktopState, req: RpcRequest) -> PreparedRpc {
    let id = req.id;
    match req.method.as_str() {
        "mesh_select_ui" => {
            let result = parse_fields!(req.params, { version:Option<String>, dir:std::path::PathBuf, confirmed:bool }).and_then(|p| {
                state.updater.select_ui(p.version.map(|version| mesh_updater::ResolvedUiBundle { version,dir:p.dir,confirmed:p.confirmed }));
                raw_null()
            });
            PreparedRpc::Immediate(OutboundFrame::from_result(id, result))
        }
        "mesh_window_reset" => {
            let reset_gen = begin_window_reset(state);
            PreparedRpc::ResetFileSaves { id, reset_gen }
        }
        "mesh_begin_save_file" => {
            let save_epoch = state.file_saves.current_generation();
            PreparedRpc::BeginSave { req, save_epoch }
        }
        "mesh_take_pending_notification" => PreparedRpc::Immediate(OutboundFrame::from_result(
            id,
            to_raw(take_pending_notification_sync(state)),
        )),
        "mesh_register_html_preview" => {
            let res = parse_fields!(req.params, { html: String })
                .and_then(|p| register_html_preview_sync(state, p.html));
            PreparedRpc::Immediate(OutboundFrame::from_result(id, res))
        }
        "mesh_revoke_html_preview" => {
            let res = parse_fields!(req.params, { id: String }).and_then(|p| {
                revoke_html_preview_sync(state, &p.id);
                raw_null()
            });
            PreparedRpc::Immediate(OutboundFrame::from_result(id, res))
        }
        _ => PreparedRpc::Spawn(req),
    }
}

/// Electron → Core 单行请求帧（`params` 保留原始 JSON 片段，零中间 DOM 分配）。
#[derive(Debug, Deserialize)]
pub struct RpcRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Option<Box<RawValue>>,
}

/// Core → Electron 单行输出帧（RPC 响应或主动宿主事件）。
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutboundFrame {
    Response {
        id: u64,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Box<RawValue>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ErrorPayload>,
    },
    Event {
        #[serde(flatten)]
        event: HostEvent,
    },
}

impl OutboundFrame {
    pub fn ok(id: u64, result: Box<RawValue>) -> Self {
        Self::Response {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn ok_null(id: u64) -> Self {
        Self::Response {
            id,
            ok: true,
            result: to_raw_value(&()).ok(),
            error: None,
        }
    }

    pub fn err(id: u64, error: ErrorPayload) -> Self {
        Self::Response {
            id,
            ok: false,
            result: None,
            error: Some(error),
        }
    }

    fn from_result(id: u64, res: Result<Box<RawValue>, ErrorPayload>) -> Self {
        match res {
            Ok(value) => Self::ok(id, value),
            Err(error) => Self::err(id, error),
        }
    }
}

/// 分发单条桌面核心异步 RPC 指令（同步顺序屏障指令已由 `prepare_rpc` 独占消费）。
pub async fn dispatch(state: Arc<DesktopState>, req: RpcRequest) -> OutboundFrame {
    let id = req.id;
    OutboundFrame::from_result(id, dispatch_inner(&state, &req.method, req.params).await)
}

async fn dispatch_inner(
    state: &DesktopState,
    method: &str,
    params: Option<Box<RawValue>>,
) -> Result<Box<RawValue>, ErrorPayload> {
    match method {
        "mesh_list_hubs" => to_raw(state.client.list_hubs().await?),
        "mesh_pair_hub" => {
            let p = parse_fields!(params, {
                code: String,
                #[serde(default)]
                device_name: Option<String>,
            })?;
            let resolved_name = match p
                .device_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(name) => name.to_owned(),
                None => tokio::task::spawn_blocking(device_name)
                    .await
                    .unwrap_or_else(|_| "MeshAgent Link".to_owned()),
            };
            let entry = state
                .client
                .pair_hub(&p.code, Some(&resolved_name), || {
                    "MeshAgent Link".to_owned()
                })
                .await?;
            to_raw(entry)
        }
        "mesh_pair_local_hub" => {
            let p = parse_fields!(params, {
                #[serde(default)]
                device_name: Option<String>,
            })?;
            to_raw(mesh_pair_local_hub(state, p.device_name).await?)
        }
        "mesh_remove_hub" => {
            let p = parse_fields!(params, { hub_id: String })?;
            state.notify.clear_hub(&p.hub_id);
            state.notifier.clear_hub(&p.hub_id);
            let res = state.client.remove_hub(&p.hub_id).await;
            state.notify.clear_hub(&p.hub_id);
            state.notifier.clear_hub(&p.hub_id);
            res?;
            raw_null()
        }
        "mesh_update_hub_network" => {
            let p = parse_fields!(params, { hub_id: String, patch: HubNetworkPatch })?;
            to_raw(state.client.update_hub_network(&p.hub_id, p.patch).await?)
        }
        "mesh_diagnose_hub_network" => {
            let p = parse_fields!(params, { hub_id: String })?;
            to_raw(state.client.diagnose_hub_network(&p.hub_id).await?)
        }
        "mesh_connect" => {
            let p = parse_fields!(params, { hub_id: String })?;
            state.client.connect(&p.hub_id).await?;
            raw_null()
        }
        "mesh_disconnect" => {
            let p = parse_fields!(params, { hub_id: String })?;
            state.client.disconnect(&p.hub_id).await?;
            raw_null()
        }
        "mesh_hub_state" => {
            let p = parse_fields!(params, { hub_id: String })?;
            to_raw(state.client.hub_state(&p.hub_id).await)
        }
        "mesh_send_command" => {
            let p = parse_fields!(params, { hub_id: String, command: Command })?;
            to_raw(state.client.send_command(&p.hub_id, p.command).await?)
        }
        "mesh_local_hub_status" => to_raw(mesh_local_hub_status(state).await?),
        "mesh_local_hub_node_id" => to_raw(mesh_local_hub_node_id(state).await?),
        "mesh_start_local_hub" => {
            mesh_start_local_hub(state).await?;
            raw_null()
        }
        "mesh_notify" => {
            let p = parse_fields!(params, {
                title: String,
                body: String,
                #[serde(default)]
                target: Option<NotifyTarget>,
            })?;
            state.notifier.show(p.title, p.body, p.target);
            raw_null()
        }
        "mesh_dismiss_session_notifications" => {
            let p = parse_fields!(params, { hub_id: String, session_id: String })?;
            state.notifier.dismiss_session(&p.hub_id, &p.session_id);
            raw_null()
        }
        "mesh_open_external" => {
            let p = parse_fields!(params, { url: String })?;
            mesh_open_external(p.url).await?;
            raw_null()
        }
        "mesh_open_local_path" => {
            let p = parse_fields!(params, { path: String })?;
            mesh_open_local_path(state, p.path).await?;
            raw_null()
        }
        "mesh_open_workspace_editor" => {
            let p = parse_fields!(params, {
                hub_id: String,
                session_id: String,
                #[serde(default)]
                file_path: Option<String>,
                #[serde(default)]
                line: Option<u32>,
            })?;
            mesh_open_workspace_editor(state, p.hub_id, p.session_id, p.file_path, p.line).await?;
            raw_null()
        }
        "mesh_fetch_html_preview" => {
            let p = parse_fields!(params, { method: String, path: String })?;
            to_raw(mesh_fetch_html_preview(state, &p.method, &p.path))
        }
        "mesh_write_save_file_chunk" => {
            let p = parse_fields!(params, { token: u64, base64: String })?;
            state.file_saves.write_chunk(p.token, p.base64).await?;
            raw_null()
        }
        "mesh_finish_save_file" => {
            let p = parse_fields!(params, { token: u64 })?;
            to_raw(state.file_saves.finish_save(p.token).await?)
        }
        "mesh_abort_save_file" => {
            let p = parse_fields!(params, { token: u64 })?;
            state.file_saves.abort_save(p.token).await;
            raw_null()
        }
        "mesh_update_state" => to_raw(state.updater.state_snapshot()),
        "mesh_ui_ready" => {
            let p = parse_fields!(params, { version:String })?;
            to_raw(state.updater.confirm_ui_ready(&p.version))
        }
        "mesh_update_check" => to_raw(state.updater.check_manual().await?),
        "mesh_update_install" => {
            let opts: InstallOptions = parse_params(params)?;
            state.updater.install_manual(opts).await?;
            raw_null()
        }
        "mesh_update_cancel_deferred" => {
            state.updater.cancel_deferred_install();
            raw_null()
        }
        "mesh_update_config" => to_raw(state.updater.get_config().await),
        "mesh_set_update_config" => {
            let p = parse_fields!(params, { input: SetUpdateConfigInput })?;
            to_raw(state.updater.set_config(p.input).await?)
        }
        "mesh_resolve_initial_ui" => {
            let updater = Arc::clone(&state.updater);
            let dto = tokio::task::spawn_blocking(move || updater.resolve_initial_ui())
                .await
                .map_err(|err| {
                    ErrorPayload::new(ErrorCode::Storage, format!("解析前端热更目录失败: {err}"))
                })?;
            to_raw(dto)
        }
        "mesh_rollback_ui_bundle" => {
            let updater = Arc::clone(&state.updater);
            let rolled = tokio::task::spawn_blocking(move || updater.rollback_unconfirmed_ui())
                .await
                .map_err(|err| {
                    ErrorPayload::new(ErrorCode::Storage, format!("回滚前端热更失败: {err}"))
                })?;
            to_raw(rolled)
        }
        "mesh_notify_clicked" => {
            let p = parse_fields!(params, {
                id: String,
                #[serde(default)]
                target: Option<NotifyTarget>,
                window_existed: bool,
            })?;
            state
                .notifier
                .handle_click(&p.id, p.target, p.window_existed);
            raw_null()
        }
        "mesh_notify_closed" => {
            let p = parse_fields!(params, { id: String })?;
            state.notifier.handle_closed(&p.id);
            raw_null()
        }
        "mesh_window_focused" => {
            state.updater.notify_window_resumed();
            state.notifier.dismiss_informational();
            raw_null()
        }
        "mesh_wake_active" => {
            state.client.pool.wake_active();
            raw_null()
        }
        _ => Err(ErrorPayload::new(
            ErrorCode::Unsupported,
            format!("未知桌面核心指令: {method}"),
        )),
    }
}

#[cfg(test)]
#[path = "rpc_tests.rs"]
mod tests;
