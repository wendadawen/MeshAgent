//! 实况推流扩展：处理无头 Chrome 弹窗/文件选择器事件与 `<select>` 探测、回填指令。

use std::collections::HashMap;

use chrono::Utc;
use mesh_protocol::{Event, EventEnvelope, WebCdpInputEvent};
use serde_json::{Value, json};

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_cdp::CdpViewport;
use crate::workspace::web_control::{AdaptiveFrameWindow, FrameDedup};
use crate::workspace::web_dialog::{
    build_apply_select_expr, build_select_probe_expr, handle_js_dialog_params,
    parse_file_chooser_intercepted, parse_js_dialog_opening, parse_select_probe_result,
    set_file_input_files_params,
};
use crate::workspace::web_stream::{CdpControl, WebFrames};
use tokio::sync::{broadcast, oneshot};
use tokio::time::Instant;

pub(super) struct SelectProbeEntry {
    pub(super) x: i32,
    pub(super) y: i32,
}

/// 实况推流循环上下文参数（避免超长参数列表）。
pub(in crate::workspace) struct CdpLoopCtx {
    pub(in crate::workspace) generation: u64,
    pub(in crate::workspace) session_id: String,
    pub(in crate::workspace) tab_id: String,
    pub(in crate::workspace) viewport: CdpViewport,
    pub(in crate::workspace) ephemeral_tx: Option<broadcast::Sender<EventEnvelope>>,
}

pub(super) struct PendingShot {
    pub(super) id: u64,
    pub(super) sent_at: Instant,
    pub(super) hi_res: bool,
    pub(super) motion_seq: u64,
    pub(super) nav_seq: u64,
}

impl PendingShot {
    pub(super) fn is_current(&self, motion_seq: u64, nav_seq: u64) -> bool {
        self.motion_seq == motion_seq && self.nav_seq == nav_seq
    }

    pub(super) fn new(id: u64, motion_seq: u64, nav_seq: u64) -> Self {
        Self {
            id,
            sent_at: Instant::now(),
            hi_res: true,
            motion_seq,
            nav_seq,
        }
    }
}

pub(super) struct FramePayload<'a> {
    pub(super) data: String,
    pub(super) url: &'a str,
    pub(super) width: u32,
    pub(super) height: u32,
}

/// 推流循环内的去重、自适应帧窗与画质状态集合（避免散落状态与过长参数列表）。
pub(super) struct FrameStreamState {
    pub(super) window: AdaptiveFrameWindow,
    pub(super) applied_quality: u8,
    pub(super) dedup: FrameDedup,
    pub(super) next_frame_id: u64,
    pub(super) track_window: bool,
}

impl FrameStreamState {
    pub(super) fn new(track_window: bool) -> Self {
        let window = AdaptiveFrameWindow::default();
        let applied_quality = window.target_jpeg_quality();
        Self {
            window,
            applied_quality,
            dedup: FrameDedup::default(),
            next_frame_id: 1,
            track_window,
        }
    }

    pub(super) fn reset_for_transition(&mut self) {
        self.window.reset_in_flight();
        self.dedup.reset();
    }
}

/// 先做帧内容去重，再登记自适应在途帧窗并发布至单槽缓冲；
/// 若覆盖了尚未取走的旧帧，立即撤销旧 `frame_id` 占位，避免触发 2s 假死与伪 RTT 缩窗。
pub(super) fn publish_stream_frame(
    frames: &WebFrames,
    ctx: &CdpLoopCtx,
    state: &mut FrameStreamState,
    now: Instant,
    payload: FramePayload<'_>,
) -> bool {
    if state.dedup.is_duplicate(&payload.data) {
        return false;
    }
    let frame_id = state
        .track_window
        .then(|| register_stream_emit(&mut state.window, &mut state.next_frame_id, now));
    let overwritten = frames.publish(
        ctx.generation,
        EventEnvelope {
            seq: 0,
            ts: Utc::now().timestamp_millis(),
            session_id: Some(ctx.session_id.clone()),
            event: Event::WebScreencastFrame {
                tab_id: ctx.tab_id.clone(),
                target_url: payload.url.to_owned(),
                title: String::new(),
                image_base64: payload.data,
                width: payload.width,
                height: payload.height,
                frame_id,
            },
        },
    );
    if let Some(dropped_fid) = overwritten {
        state.window.cancel_in_flight(dropped_fid);
    }
    true
}

/// 生成单条 CDP JSON-RPC 文本帧。
pub(super) fn cdp_msg(
    id: u64,
    method: &str,
    params: Value,
) -> tokio_tungstenite::tungstenite::Message {
    tokio_tungstenite::tungstenite::Message::Text(
        json!({ "id": id, "method": method, "params": params })
            .to_string()
            .into(),
    )
}

/// 向当前附着的连接发布一条轻量控制事件（`seq = 0`）。
pub(super) fn emit_overlay_event(
    tx: &tokio::sync::broadcast::Sender<EventEnvelope>,
    session_id: &str,
    event: Event,
) {
    let _ = tx.send(EventEnvelope {
        seq: 0,
        ts: Utc::now().timestamp_millis(),
        session_id: Some(session_id.to_owned()),
        event,
    });
}

/// 当用户左键点击画布时构造 `<select>` 探测消息（若超出上限返回 `None`）。
pub(super) fn maybe_probe_select_on_click(
    ev: &WebCdpInputEvent,
    next_id: &mut u64,
    pending_selects: &mut HashMap<u64, SelectProbeEntry>,
) -> Option<tokio_tungstenite::tungstenite::Message> {
    if pending_selects.len() >= 8 {
        return None;
    }
    let (x, y) = match ev {
        WebCdpInputEvent::MouseDown {
            x,
            y,
            button,
            click_count: 1,
        } if button.is_empty() || button == "left" => (*x, *y),
        WebCdpInputEvent::Click { x, y, button } if button.is_empty() || button == "left" => {
            (*x, *y)
        }
        _ => return None,
    };
    let eval_id = *next_id;
    *next_id += 1;
    let selector_id = format!("mesh-sel-{eval_id}");
    pending_selects.insert(eval_id, SelectProbeEntry { x, y });
    Some(cdp_msg(
        eval_id,
        "Runtime.evaluate",
        json!({
            "expression": build_select_probe_expr(x, y, &selector_id),
            "returnByValue": true,
        }),
    ))
}

/// 检测当前目标 JPEG 质量是否与已应用质量档位不同；变化时返回重启 screencast 所需的指令对。
pub(super) fn maybe_sync_quality(
    window: &AdaptiveFrameWindow,
    applied_quality: &mut u8,
    vp: CdpViewport,
    next_id: &mut u64,
) -> Option<[tokio_tungstenite::tungstenite::Message; 2]> {
    let next_q = window.target_jpeg_quality();
    if next_q == *applied_quality {
        return None;
    }
    *applied_quality = next_q;
    let stop_id = *next_id;
    let start_id = *next_id + 1;
    *next_id += 2;
    Some([
        cdp_msg(stop_id, "Page.stopScreencast", json!({})),
        cdp_msg(
            start_id,
            "Page.startScreencast",
            crate::workspace::web_cdp::screencast_params_with_quality(vp, next_q),
        ),
    ])
}

/// 把扩展控制指令翻译为 CDP 消息；非扩展指令原样返回 `Err(ctrl)` 交回主循环处理。
pub(super) fn translate_ext_control(
    ctrl: CdpControl,
    next_id: &mut u64,
    state: &mut FrameStreamState,
    vp: CdpViewport,
    now: tokio::time::Instant,
) -> Result<Vec<tokio_tungstenite::tungstenite::Message>, CdpControl> {
    match ctrl {
        CdpControl::FrameAck { frame_id } => {
            state.window.on_ack(frame_id, now);
            Ok(
                maybe_sync_quality(&state.window, &mut state.applied_quality, vp, next_id)
                    .map(|pair| pair.into_iter().collect())
                    .unwrap_or_default(),
            )
        }
        CdpControl::HandleDialog {
            accept,
            prompt_text,
        } => {
            let id = *next_id;
            *next_id += 1;
            Ok(vec![cdp_msg(
                id,
                "Page.handleJavaScriptDialog",
                handle_js_dialog_params(accept, prompt_text.as_deref()),
            )])
        }
        CdpControl::SelectOption {
            selector_id,
            indices,
        } => {
            let id = *next_id;
            *next_id += 1;
            let expr = build_apply_select_expr(&selector_id, &indices);
            Ok(vec![cdp_msg(
                id,
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
            )])
        }
        CdpControl::SetFileInput {
            backend_node_id,
            paths,
        } => {
            let id = *next_id;
            *next_id += 1;
            Ok(vec![cdp_msg(
                id,
                "DOM.setFileInputFiles",
                set_file_input_files_params(backend_node_id, &paths),
            )])
        }
        other => Err(other),
    }
}

/// 解析 `<select>` 探测回包或无头弹窗/文件选择器事件，并推送给客户端。
pub(super) fn handle_ext_cdp_message(
    val: &Value,
    tab_id: &str,
    pending_selects: &mut HashMap<u64, SelectProbeEntry>,
) -> Option<Event> {
    if let Some(id) = val.get("id").and_then(Value::as_u64)
        && let Some(entry) = pending_selects.remove(&id)
    {
        return parse_select_probe_result(tab_id, entry.x, entry.y, val);
    }
    let method = val.get("method").and_then(Value::as_str)?;
    let params = val.get("params")?;
    match method {
        "Page.javascriptDialogOpening" => parse_js_dialog_opening(tab_id, params),
        "Page.fileChooserIntercepted" => parse_file_chooser_intercepted(tab_id, params),
        _ => None,
    }
}

/// 生成附着初始化所需的 CDP 指令队列（含可选无头拦截指令），并返回首张高分截图 ID。
pub(super) fn build_init_msgs(
    next_id: &mut u64,
    vp: CdpViewport,
    quality: u8,
    enable_overlay: bool,
) -> (Vec<tokio_tungstenite::tungstenite::Message>, u64) {
    use crate::workspace::web_cdp::{
        capture_screenshot_hi_res_params, device_metrics_params, screencast_params_with_quality,
    };
    let shot_id = *next_id + 5;
    let mut msgs = vec![
        cdp_msg(*next_id, "Page.enable", json!({})),
        cdp_msg(
            *next_id + 1,
            "Input.setInterceptDrags",
            json!({ "enabled": true }),
        ),
        cdp_msg(*next_id + 2, "Page.bringToFront", json!({})),
        cdp_msg(
            *next_id + 3,
            "Emulation.setDeviceMetricsOverride",
            device_metrics_params(vp),
        ),
        cdp_msg(
            *next_id + 4,
            "Page.startScreencast",
            screencast_params_with_quality(vp, quality),
        ),
        cdp_msg(
            shot_id,
            "Page.captureScreenshot",
            capture_screenshot_hi_res_params(),
        ),
    ];
    *next_id += 6;
    if enable_overlay {
        msgs.extend(extra_init_msgs(next_id));
    }
    (msgs, shot_id)
}

/// 生成视口重排所需的 CDP 指令队列，并返回补拍高分截图 ID。
pub(super) fn build_resize_msgs(
    next_id: &mut u64,
    vp: CdpViewport,
    quality: u8,
) -> ([tokio_tungstenite::tungstenite::Message; 4], u64) {
    use crate::workspace::web_cdp::{
        capture_screenshot_hi_res_params, device_metrics_params, screencast_params_with_quality,
    };
    let shot_id = *next_id + 3;
    let msgs = [
        cdp_msg(*next_id, "Page.bringToFront", json!({})),
        cdp_msg(
            *next_id + 1,
            "Emulation.setDeviceMetricsOverride",
            device_metrics_params(vp),
        ),
        cdp_msg(
            *next_id + 2,
            "Page.startScreencast",
            screencast_params_with_quality(vp, quality),
        ),
        cdp_msg(
            shot_id,
            "Page.captureScreenshot",
            capture_screenshot_hi_res_params(),
        ),
    ];
    *next_id += 4;
    (msgs, shot_id)
}

pub(super) fn complete_eval_reply(
    val: &Value,
    reply: oneshot::Sender<Result<String, WorkspaceError>>,
) {
    if val.get("error").is_some() || val.pointer("/result/exceptionDetails").is_some() {
        let _ = reply.send(Err(WorkspaceError::Io("提取页面文本失败".into())));
    } else {
        let extracted = val
            .pointer("/result/result/value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let _ = reply.send(Ok(extracted));
    }
}

/// 生成附着初始化所需的额外无头拦截指令（DOM 与文件选择器拦截）。
fn extra_init_msgs(next_id: &mut u64) -> [tokio_tungstenite::tungstenite::Message; 2] {
    let dom_id = *next_id;
    let file_id = *next_id + 1;
    *next_id += 2;
    [
        cdp_msg(dom_id, "DOM.enable", json!({})),
        cdp_msg(
            file_id,
            "Page.setInterceptFileChooserDialog",
            json!({ "enabled": true }),
        ),
    ]
}

/// 根据帧流窗口计算下一次可发送时的帧 ID 并更新去重与发送记录。
pub(super) fn register_stream_emit(
    window: &mut AdaptiveFrameWindow,
    next_frame_id: &mut u64,
    now: tokio::time::Instant,
) -> u64 {
    let fid = *next_frame_id;
    *next_frame_id = next_frame_id.saturating_add(1);
    window.on_send(fid, now);
    fid
}

pub(super) fn run_cdp_loop_shutdown_msgs(
    next_id: u64,
) -> [tokio_tungstenite::tungstenite::Message; 2] {
    [
        cdp_msg(next_id, "Page.stopScreencast", json!({})),
        cdp_msg(
            next_id + 1,
            "Emulation.clearDeviceMetricsOverride",
            json!({}),
        ),
    ]
}

pub(super) const MAX_PENDING_EVALS: usize = 32;

pub(super) async fn dispatch_extract_selection(
    eval_id: u64,
    reply: oneshot::Sender<Result<String, WorkspaceError>>,
    pending_evals: &mut HashMap<u64, oneshot::Sender<Result<String, WorkspaceError>>>,
    sink: &mut (impl futures_util::Sink<tokio_tungstenite::tungstenite::Message> + Unpin),
) -> bool {
    pending_evals.retain(|_, sender| !sender.is_closed());
    if reply.is_closed() {
        return true;
    }
    if pending_evals.len() >= MAX_PENDING_EVALS {
        let _ = reply.send(Err(WorkspaceError::Io("提取页面文本请求过多".into())));
        return true;
    }
    pending_evals.insert(eval_id, reply);
    let msg = cdp_msg(
        eval_id,
        "Runtime.evaluate",
        json!({
            "expression": crate::workspace::web_cdp::EXTRACT_SELECTION_EXPR,
            "returnByValue": true,
        }),
    );
    if !crate::workspace::web_stream::send_ws_timed(sink, msg).await {
        if let Some(tx) = pending_evals.remove(&eval_id) {
            let _ = tx.send(Err(WorkspaceError::Io("CDP 连接已断开".into())));
        }
        return false;
    }
    true
}

const MAX_PENDING_HISTORY: usize = 16;

pub(super) fn build_nav_command(
    act: crate::workspace::web_stream::CdpNav,
    next_id: u64,
    pending_history: &mut HashMap<u64, i64>,
) -> (&'static str, Value) {
    use crate::workspace::web_stream::CdpNav;
    match act {
        CdpNav::Goto(url) => ("Page.navigate", json!({ "url": url })),
        CdpNav::Reload => ("Page.reload", json!({})),
        CdpNav::Back => {
            if pending_history.len() >= MAX_PENDING_HISTORY {
                pending_history.clear();
            }
            pending_history.insert(next_id, -1);
            ("Page.getNavigationHistory", json!({}))
        }
        CdpNav::Forward => {
            if pending_history.len() >= MAX_PENDING_HISTORY {
                pending_history.clear();
            }
            pending_history.insert(next_id, 1);
            ("Page.getNavigationHistory", json!({}))
        }
    }
}

pub(super) fn parse_screencast_dims(params: &Value, default_w: u32, default_h: u32) -> (u32, u32) {
    let w = params
        .pointer("/metadata/deviceWidth")
        .and_then(Value::as_u64)
        .unwrap_or(default_w as u64) as u32;
    let h = params
        .pointer("/metadata/deviceHeight")
        .and_then(Value::as_u64)
        .unwrap_or(default_h as u64) as u32;
    (w, h)
}
