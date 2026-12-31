//! Electron 主进程与 `mesh-desktop-core` 间的 NDJSON stdio 强类型 RPC 分发器。

use std::sync::Arc;

use mesh_connector::HubNetworkPatch;
use mesh_protocol::{Command, ErrorCode, ErrorPayload};
use mesh_updater::SetUpdateConfigInput;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

pub async fn dispatch_begin_save(
    state: Arc<DesktopState>,
    req: RpcRequest,
    save_epoch: u64,
) -> OutboundFrame {
    let id = req.id;
    let res = parse_params::<BeginSaveParams>(req.params).map(|p| p.file_name);
    let out = match res {
        Ok(file_name) => state
            .file_saves
            .begin_save_in_dir_with_epoch(state.config.downloads_dir.clone(), file_name, save_epoch)
            .await
            .and_then(to_json),
        Err(err) => Err(err),
    };
    match out {
        Ok(value) => OutboundFrame::ok(id, value),
        Err(error) => OutboundFrame::err(id, error),
    }
}

fn take_pending_notification_sync(state: &DesktopState) -> Option<NotifyTarget> {
    let _epoch = lock_window_guard(state);
    state.notify.take_pending()
}

fn register_html_preview_sync(state: &DesktopState, html: String) -> Result<Value, ErrorPayload> {
    let _epoch = lock_window_guard(state);
    let handle = state
        .html_preview
        .register(html)
        .map_err(|detail| ErrorPayload::new(ErrorCode::InvalidInput, detail))?;
    to_json(handle)
}

fn revoke_html_preview_sync(state: &DesktopState, id: &str) {
    let _epoch = lock_window_guard(state);
    state.html_preview.revoke(id);
}

/// 在读取 `stdin` 后立即按到达顺序完成窗口生命周期状态切换，仅把慢 I/O 与普通 RPC 交给并发任务。
pub fn prepare_rpc(state: &DesktopState, req: RpcRequest) -> PreparedRpc {
    let id = req.id;
    match req.method.as_str() {
        "mesh_window_reset" => {
            let reset_gen = begin_window_reset(state);
            PreparedRpc::ResetFileSaves { id, reset_gen }
        }
        "mesh_begin_save_file" => {
            let save_epoch = state.file_saves.current_generation();
            PreparedRpc::BeginSave { req, save_epoch }
        }
        "mesh_take_pending_notification" => {
            let frame = match to_json(take_pending_notification_sync(state)) {
                Ok(value) => OutboundFrame::ok(id, value),
                Err(err) => OutboundFrame::err(id, err),
            };
            PreparedRpc::Immediate(frame)
        }
        "mesh_register_html_preview" => {
            let res = parse_params::<HtmlParams>(req.params)
                .and_then(|p| register_html_preview_sync(state, p.html));
            PreparedRpc::Immediate(match res {
                Ok(value) => OutboundFrame::ok(id, value),
                Err(err) => OutboundFrame::err(id, err),
            })
        }
        "mesh_revoke_html_preview" => {
            let res = parse_params::<IdParams>(req.params).map(|p| {
                revoke_html_preview_sync(state, &p.id);
                Value::Null
            });
            PreparedRpc::Immediate(match res {
                Ok(value) => OutboundFrame::ok(id, value),
                Err(err) => OutboundFrame::err(id, err),
            })
        }
        _ => PreparedRpc::Spawn(req),
    }
}

/// Electron → Core 单行请求帧。
#[derive(Debug, Deserialize)]
pub struct RpcRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// Core → Electron 单行输出帧（RPC 响应或主动宿主事件）。
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutboundFrame {
    Response {
        id: u64,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ErrorPayload>,
    },
    Event {
        #[serde(flatten)]
        event: HostEvent,
    },
}

impl OutboundFrame {
    pub fn ok(id: u64, result: Value) -> Self {
        Self::Response {
            id,
            ok: true,
            result: Some(result),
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
}

fn parse_params<T: for<'de> Deserialize<'de>>(params: Value) -> Result<T, ErrorPayload> {
    let normalized = if params.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        params
    };
    serde_json::from_value(normalized)
        .map_err(|err| ErrorPayload::new(ErrorCode::InvalidInput, format!("指令参数无效: {err}")))
}

fn to_json<T: Serialize>(value: T) -> Result<Value, ErrorPayload> {
    serde_json::to_value(value)
        .map_err(|err| ErrorPayload::new(ErrorCode::Unknown, format!("响应序列化失败: {err}")))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairParams {
    code: String,
    #[serde(default)]
    device_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HubIdParams {
    hub_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateNetworkParams {
    hub_id: String,
    patch: HubNetworkPatch,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendCommandParams {
    hub_id: String,
    command: Command,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NotifyParams {
    title: String,
    body: String,
    #[serde(default)]
    target: Option<NotifyTarget>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DismissSessionParams {
    hub_id: String,
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UrlParams {
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PathParams {
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PairLocalParams {
    #[serde(default)]
    device_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenEditorParams {
    hub_id: String,
    session_id: String,
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HtmlParams {
    html: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdParams {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BeginSaveParams {
    file_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WriteChunkParams {
    token: u64,
    base64: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenParams {
    token: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetUpdateConfigParams {
    input: SetUpdateConfigInput,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FetchPreviewParams {
    method: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NotifyClickedParams {
    id: String,
    #[serde(default)]
    target: Option<NotifyTarget>,
    window_existed: bool,
}

/// 分发单条桌面核心 RPC 指令（含 UI 通用 `mesh_*` 与 Electron 宿主内部回调）。
pub async fn dispatch(state: Arc<DesktopState>, req: RpcRequest) -> OutboundFrame {
    let id = req.id;
    match dispatch_inner(&state, &req.method, req.params).await {
        Ok(value) => OutboundFrame::ok(id, value),
        Err(error) => OutboundFrame::err(id, error),
    }
}

async fn dispatch_inner(
    state: &DesktopState,
    method: &str,
    params: Value,
) -> Result<Value, ErrorPayload> {
    match method {
        "mesh_list_hubs" => to_json(state.client.list_hubs().await?),
        "mesh_pair_hub" => {
            let p: PairParams = parse_params(params)?;
            let entry = state
                .client
                .pair_hub(&p.code, p.device_name.as_deref(), device_name)
                .await?;
            to_json(entry)
        }
        "mesh_pair_local_hub" => {
            let p: PairLocalParams = if params.is_null() {
                PairLocalParams { device_name: None }
            } else {
                parse_params(params)?
            };
            to_json(mesh_pair_local_hub(state, p.device_name).await?)
        }
        "mesh_remove_hub" => {
            let p: HubIdParams = parse_params(params)?;
            state.notify.clear_hub(&p.hub_id);
            state.notifier.clear_hub(&p.hub_id);
            let res = state.client.remove_hub(&p.hub_id).await;
            state.notify.clear_hub(&p.hub_id);
            state.notifier.clear_hub(&p.hub_id);
            res?;
            Ok(Value::Null)
        }
        "mesh_update_hub_network" => {
            let p: UpdateNetworkParams = parse_params(params)?;
            to_json(state.client.update_hub_network(&p.hub_id, p.patch).await?)
        }
        "mesh_diagnose_hub_network" => {
            let p: HubIdParams = parse_params(params)?;
            to_json(state.client.diagnose_hub_network(&p.hub_id).await?)
        }
        "mesh_connect" => {
            let p: HubIdParams = parse_params(params)?;
            state.client.connect(&p.hub_id).await?;
            Ok(Value::Null)
        }
        "mesh_disconnect" => {
            let p: HubIdParams = parse_params(params)?;
            state.client.disconnect(&p.hub_id).await?;
            Ok(Value::Null)
        }
        "mesh_hub_state" => {
            let p: HubIdParams = parse_params(params)?;
            to_json(state.client.hub_state(&p.hub_id).await)
        }
        "mesh_send_command" => {
            let p: SendCommandParams = parse_params(params)?;
            to_json(state.client.send_command(&p.hub_id, p.command).await?)
        }
        "mesh_local_hub_status" => to_json(mesh_local_hub_status(state).await?),
        "mesh_local_hub_node_id" => to_json(mesh_local_hub_node_id(state).await?),
        "mesh_start_local_hub" => {
            mesh_start_local_hub(state).await?;
            Ok(Value::Null)
        }
        "mesh_notify" => {
            let p: NotifyParams = parse_params(params)?;
            state.notifier.show(p.title, p.body, p.target);
            Ok(Value::Null)
        }
        "mesh_dismiss_session_notifications" => {
            let p: DismissSessionParams = parse_params(params)?;
            state.notifier.dismiss_session(&p.hub_id, &p.session_id);
            Ok(Value::Null)
        }
        "mesh_take_pending_notification" => to_json(take_pending_notification_sync(state)),
        "mesh_open_external" => {
            let p: UrlParams = parse_params(params)?;
            mesh_open_external(p.url).await?;
            Ok(Value::Null)
        }
        "mesh_open_local_path" => {
            let p: PathParams = parse_params(params)?;
            mesh_open_local_path(state, p.path).await?;
            Ok(Value::Null)
        }
        "mesh_open_workspace_editor" => {
            let p: OpenEditorParams = parse_params(params)?;
            mesh_open_workspace_editor(state, p.hub_id, p.session_id, p.file_path, p.line).await?;
            Ok(Value::Null)
        }
        "mesh_register_html_preview" => {
            let p: HtmlParams = parse_params(params)?;
            register_html_preview_sync(state, p.html)
        }
        "mesh_revoke_html_preview" => {
            let p: IdParams = parse_params(params)?;
            revoke_html_preview_sync(state, &p.id);
            Ok(Value::Null)
        }
        "mesh_fetch_html_preview" => {
            let p: FetchPreviewParams = parse_params(params)?;
            to_json(mesh_fetch_html_preview(state, &p.method, &p.path))
        }
        "mesh_begin_save_file" => {
            let p: BeginSaveParams = parse_params(params)?;
            let token = state
                .file_saves
                .begin_save_in_dir(state.config.downloads_dir.clone(), p.file_name)
                .await?;
            to_json(token)
        }
        "mesh_write_save_file_chunk" => {
            let p: WriteChunkParams = parse_params(params)?;
            state.file_saves.write_chunk(p.token, p.base64).await?;
            Ok(Value::Null)
        }
        "mesh_finish_save_file" => {
            let p: TokenParams = parse_params(params)?;
            to_json(state.file_saves.finish_save(p.token).await?)
        }
        "mesh_abort_save_file" => {
            let p: TokenParams = parse_params(params)?;
            state.file_saves.abort_save(p.token).await;
            Ok(Value::Null)
        }
        "mesh_update_state" => {
            state.updater.confirm_ui_ready();
            to_json(state.updater.state_snapshot())
        }
        "mesh_update_check" => to_json(state.updater.check_manual().await?),
        "mesh_update_install" => {
            let opts: InstallOptions = if params.is_null() {
                InstallOptions::default()
            } else {
                parse_params(params)?
            };
            state.updater.install_manual(opts).await?;
            Ok(Value::Null)
        }
        "mesh_update_cancel_deferred" => {
            state.updater.cancel_deferred_install();
            Ok(Value::Null)
        }
        "mesh_update_config" => to_json(state.updater.get_config().await),
        "mesh_set_update_config" => {
            let p: SetUpdateConfigParams = parse_params(params)?;
            to_json(state.updater.set_config(p.input).await?)
        }
        "mesh_notify_clicked" => {
            let p: NotifyClickedParams = parse_params(params)?;
            state
                .notifier
                .handle_click(&p.id, p.target, p.window_existed);
            Ok(Value::Null)
        }
        "mesh_notify_closed" => {
            let p: IdParams = parse_params(params)?;
            state.notifier.handle_closed(&p.id);
            Ok(Value::Null)
        }
        "mesh_window_focused" => {
            state.updater.notify_window_resumed();
            state.notifier.dismiss_informational();
            Ok(Value::Null)
        }
        "mesh_wake_active" => {
            state.client.pool.wake_active();
            Ok(Value::Null)
        }
        "mesh_window_reset" => {
            reset_window_state(state).await;
            Ok(Value::Null)
        }
        _ => Err(ErrorPayload::new(
            ErrorCode::Unsupported,
            format!("未知桌面核心指令: {method}"),
        )),
    }
}

async fn reset_window_state(state: &DesktopState) {
    let reset_gen = begin_window_reset(state);
    finish_window_reset(state, reset_gen).await;
}

#[cfg(test)]
#[path = "rpc_tests.rs"]
mod tests;
