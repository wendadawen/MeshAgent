//! CDP 实况推流循环：混合 screencast 与静止高分屏 WebP 补帧（交互跟手 + 静止锐利防回糊）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use mesh_protocol::WebCdpInputEvent;
#[cfg(test)]
use mesh_protocol::{Event, EventEnvelope};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_cdp::{
    CdpViewport, MAX_HI_RES_WEBP_B64_BYTES, capture_screenshot_hi_res_params,
    capture_screenshot_jpeg_params, cdp_input_messages, device_metrics_params, merge_input,
    screencast_params_with_quality,
};
use crate::workspace::web_control::{AdaptiveFrameWindow, FrameDedup};
use crate::workspace::web_window::history_target_entry;

#[cfg(test)]
const MAX_PENDING_EVALS: usize = 32;
#[cfg(test)]
const MIN_STREAM_FRAME_INTERVAL: Duration = Duration::from_millis(50);
const MAX_CDP_FRAME_BYTES: usize = 4 * 1024 * 1024;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const SHOT_GRACE: Duration = Duration::from_millis(1500);
const HI_RES_REFINE_DELAY: Duration = Duration::from_millis(220);
const MIN_ANIM_REFINE_INTERVAL: Duration = Duration::from_millis(650);
const HI_RES_HOLD_WINDOW: Duration = Duration::from_millis(350);
const ACTIVE_MOTION_WINDOW: Duration = Duration::from_millis(450);
const BRING_TO_FRONT_INTERVAL: Duration = Duration::from_secs(3);
const FIRST_FRAME_STALL_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) enum CdpLoopExit {
    Normal,
    Disconnected,
    FrameUnavailable,
}

pub(super) enum CdpNav {
    Goto(String),
    Reload,
    Back,
    Forward,
}

pub(super) enum CdpControl {
    Input(WebCdpInputEvent),
    Navigate(CdpNav),
    Resize(CdpViewport),
    ExtractSelection {
        reply: oneshot::Sender<Result<String, WorkspaceError>>,
    },
    FrameAck {
        frame_id: u64,
    },
    HandleDialog {
        accept: bool,
        prompt_text: Option<String>,
    },
    SelectOption {
        selector_id: String,
        indices: Vec<u32>,
    },
    SetFileInput {
        backend_node_id: u64,
        paths: Vec<String>,
    },
}

#[path = "web_stream_ext.rs"]
mod ext;
#[path = "web_frames.rs"]
mod frames;
pub(in crate::workspace) use ext::CdpLoopCtx;
use ext::PendingShot;
pub(crate) use frames::WebFrames;

pub(super) async fn send_ws_timed(
    sink: &mut (impl futures_util::Sink<Message> + Unpin),
    msg: Message,
) -> bool {
    matches!(
        tokio::time::timeout(WS_SEND_TIMEOUT, sink.send(msg)).await,
        Ok(Ok(()))
    )
}

#[cfg(test)]
pub(super) async fn run_cdp_loop<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    ctrl_rx: mpsc::Receiver<CdpControl>,
    frames: Arc<WebFrames>,
    generation: u64,
    session_id: String,
    tab_id: String,
    viewport: CdpViewport,
) -> CdpLoopExit
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    run_cdp_loop_with_ctx(
        ws,
        ctrl_rx,
        frames,
        CdpLoopCtx {
            generation,
            session_id,
            tab_id,
            viewport,
            ephemeral_tx: None,
        },
    )
    .await
}

pub(super) async fn run_cdp_loop_with_ctx<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    mut ctrl_rx: mpsc::Receiver<CdpControl>,
    frames: Arc<WebFrames>,
    ctx: CdpLoopCtx,
) -> CdpLoopExit
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let generation = ctx.generation;
    let session_id = ctx.session_id.clone();
    let tab_id = ctx.tab_id.clone();
    let mut vp = ctx.viewport;
    let ephemeral_tx: Option<broadcast::Sender<mesh_protocol::EventEnvelope>> =
        ctx.ephemeral_tx.clone();
    let (mut sink, mut stream) = ws.split();
    let mut next_id: u64 = 1;
    let send_cmd = ext::cdp_msg;
    let mut frame_window = AdaptiveFrameWindow::default();
    let mut dedup = FrameDedup::default();
    let mut next_frame_id: u64 = 1;
    let mut pending_selects: HashMap<u64, ext::SelectProbeEntry> = HashMap::new();
    let mut nav_seq = 0_u64;
    let mut pending_shot = Some(PendingShot::new(next_id + 5, 0, nav_seq));
    let mut peeked_ctrl: Option<CdpControl> = None;
    let mut pending_evals: HashMap<u64, oneshot::Sender<Result<String, WorkspaceError>>> =
        HashMap::new();
    let mut pending_history: HashMap<u64, i64> = HashMap::new();
    let mut has_hi_res = false;
    let mut hi_res_at: Option<Instant> = None;
    let mut last_hover_at: Option<Instant> = None;
    let mut motion_seq: u64 = 0;
    let mut hi_res_motion_seq: u64 = 0;
    let mut consecutive_shot_errors: u8 = 0;
    let mut first_shot_error_at: Option<Instant> = None;
    let mut last_frame_at: Option<Instant> = None;
    let mut last_stream_emit_at: Option<Instant> = None;
    let mut last_motion_at: Option<Instant> = None;
    let mut last_front_at: Option<Instant> = Some(Instant::now());
    let mut last_refine_sent_at: Option<Instant> = None;
    let mut first_frame_deadline = Instant::now() + FIRST_FRAME_STALL_TIMEOUT;
    let mut refine_deadline: Option<Instant> = None;
    let init_msgs = [
        send_cmd(next_id, "Page.enable", json!({})),
        send_cmd(
            next_id + 1,
            "Input.setInterceptDrags",
            json!({ "enabled": true }),
        ),
        send_cmd(next_id + 2, "Page.bringToFront", json!({})),
        send_cmd(
            next_id + 3,
            "Emulation.setDeviceMetricsOverride",
            device_metrics_params(vp),
        ),
        send_cmd(
            next_id + 4,
            "Page.startScreencast",
            screencast_params_with_quality(vp, frame_window.target_jpeg_quality()),
        ),
        send_cmd(
            next_id + 5,
            "Page.captureScreenshot",
            capture_screenshot_hi_res_params(),
        ),
    ];
    next_id += 6;
    let extra_msgs = if ephemeral_tx.is_some() {
        Some(ext::extra_init_msgs(&mut next_id))
    } else {
        None
    };
    for msg in init_msgs
        .into_iter()
        .chain(extra_msgs.into_iter().flatten())
    {
        if ctrl_rx.is_closed() {
            return CdpLoopExit::Normal;
        }
        if !send_ws_timed(&mut sink, msg).await {
            return CdpLoopExit::Disconnected;
        }
    }

    let mut cur_url = String::new();

    loop {
        // 句柄独占发送端：移除句柄即取消，不能等待积压输入或预取指令被逐个消费。
        if ctrl_rx.is_closed() {
            break;
        }
        let refine_sleep = async {
            if let Some(at) = refine_deadline {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = tokio::time::sleep_until(first_frame_deadline), if last_frame_at.is_none() => {
                tracing::error!(
                    tab_id = %tab_id,
                    "CDP 页面未能返回首帧"
                );
                return CdpLoopExit::FrameUnavailable;
            }
            _ = refine_sleep => {
                refine_deadline = None;
                let now = Instant::now();
                if let Some(shot) = &pending_shot
                    && shot.is_current(motion_seq, nav_seq)
                    && now < shot.sent_at + SHOT_GRACE
                {
                    refine_deadline = Some(shot.sent_at + SHOT_GRACE);
                    continue;
                }
                let shot_id = next_id;
                next_id += 1;
                pending_shot = Some(PendingShot::new(shot_id, motion_seq, nav_seq));
                last_refine_sent_at = Some(now);
                if !send_ws_timed(
                    &mut sink,
                    send_cmd(shot_id, "Page.captureScreenshot", capture_screenshot_hi_res_params()),
                ).await {
                    return CdpLoopExit::Disconnected;
                }
            }
            ctrl = async {
                if let Some(c) = peeked_ctrl.take() {
                    Some(c)
                } else {
                    ctrl_rx.recv().await
                }
            } => {
                if ctrl_rx.is_closed() { break; }
                match ctrl {
                    None => break,
                    Some(other_ctrl) => match ext::translate_ext_control(other_ctrl, &mut next_id, &mut frame_window, Instant::now()) {
                        Ok(Some((msg, restart_quality))) => {
                            if !send_ws_timed(&mut sink, msg).await { return CdpLoopExit::Disconnected; }
                            if let Some(q) = restart_quality {
                                let start = send_cmd(next_id, "Page.startScreencast", screencast_params_with_quality(vp, q));
                                next_id += 1;
                                if !send_ws_timed(&mut sink, start).await { return CdpLoopExit::Disconnected; }
                            }
                            continue;
                        }
                        Ok(None) => continue,
                        Err(CdpControl::Resize(next_vp)) => {
                        if next_vp == vp {
                            continue;
                        }
                        vp = next_vp;
                        frames.invalidate(generation);
                        dedup.reset();
                        has_hi_res = false;
                        last_stream_emit_at = None;
                        motion_seq = motion_seq.saturating_add(1);
                        refine_deadline = None;
                        last_front_at = Some(Instant::now());
                        let shot_id = next_id + 3;
                        nav_seq += 1;
                        pending_shot = Some(PendingShot::new(shot_id, motion_seq, nav_seq));
                        let resize_msgs = [
                            send_cmd(next_id, "Page.bringToFront", json!({})),
                            send_cmd(next_id + 1, "Emulation.setDeviceMetricsOverride", device_metrics_params(vp)),
                            send_cmd(next_id + 2, "Page.startScreencast", screencast_params_with_quality(vp, frame_window.target_jpeg_quality())),
                            send_cmd(shot_id, "Page.captureScreenshot", capture_screenshot_hi_res_params()),
                        ];
                        next_id += 4;
                        for msg in resize_msgs {
                            if !send_ws_timed(&mut sink, msg).await {
                                return CdpLoopExit::Disconnected;
                            }
                        }
                    }
                    Err(CdpControl::Input(mut ev)) => {
                        // 合并通道中已积压的相邻滚轮与指针移动，消除快滑时的输入排队延迟。
                        while let Ok(next) = ctrl_rx.try_recv() {
                            if let CdpControl::Input(input) = &next && merge_input(&mut ev, input) {
                                continue;
                            }
                            peeked_ctrl = Some(next);
                            break;
                        }
                        if ctrl_rx.is_closed() { break; }
                        let now = Instant::now();
                        let is_hover = matches!(ev, WebCdpInputEvent::MouseMove { buttons: 0, .. });
                        if is_hover {
                            last_hover_at = Some(now);
                        } else {
                            // 普通悬停不能延长低分辨率推流窗口；实际画面变动由 screencast 触发高清补帧。
                            motion_seq = motion_seq.saturating_add(1);
                            last_motion_at = Some(now);
                            refine_deadline = Some(now + HI_RES_REFINE_DELAY);
                        }
                        let need_front = last_front_at
                            .is_none_or(|t| now.saturating_duration_since(t) >= BRING_TO_FRONT_INTERVAL);
                        if need_front {
                            last_front_at = Some(now);
                            let msg = send_cmd(next_id, "Page.bringToFront", json!({}));
                            next_id += 1;
                            if !send_ws_timed(&mut sink, msg).await {
                                return CdpLoopExit::Disconnected;
                            }
                        }
                        let select_probe = ephemeral_tx.as_ref().and_then(|_| {
                            ext::maybe_probe_select_on_click(&ev, &mut next_id, &mut pending_selects)
                        });
                        for (method, params) in cdp_input_messages(ev) {
                            if ctrl_rx.is_closed() { break; }
                            let msg = send_cmd(next_id, method, params);
                            next_id += 1;
                            if !send_ws_timed(&mut sink, msg).await {
                                return CdpLoopExit::Disconnected;
                            }
                        }
                        if let Some(probe) = select_probe && !send_ws_timed(&mut sink, probe).await {
                            return CdpLoopExit::Disconnected;
                        }
                    }
                    Err(CdpControl::ExtractSelection { reply }) => {
                        let eval_id = next_id;
                        next_id += 1;
                        if !ext::dispatch_extract_selection(eval_id, reply, &mut pending_evals, &mut sink).await {
                            return CdpLoopExit::Disconnected;
                        }
                    }
                    Err(CdpControl::Navigate(act)) => {
                        let now = Instant::now();
                        if last_frame_at.is_none() {
                            first_frame_deadline = now + FIRST_FRAME_STALL_TIMEOUT;
                        }
                        frames.invalidate(generation);
                        dedup.reset();
                        has_hi_res = false;
                        last_stream_emit_at = None;
                        motion_seq = motion_seq.saturating_add(1);
                        last_motion_at = Some(now);
                        last_front_at = Some(now);
                        pending_shot = None;
                        refine_deadline = Some(now + HI_RES_REFINE_DELAY);
                        let front = send_cmd(next_id, "Page.bringToFront", json!({}));
                        next_id += 1;
                        if !send_ws_timed(&mut sink, front).await { return CdpLoopExit::Disconnected; }
                        if ctrl_rx.is_closed() { break; }
                        let (method, params) = ext::build_nav_command(act, next_id, &mut pending_history);
                        let msg = send_cmd(next_id, method, params);
                        next_id += 1;
                        if !send_ws_timed(&mut sink, msg).await { return CdpLoopExit::Disconnected; }
                    }
                    Err(_) => continue,
                    },
                }
            }
            frame = stream.next() => {
                let text = match frame {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Ping(payload))) => {
                        if !send_ws_timed(&mut sink, Message::Pong(payload)).await {
                            break;
                        }
                        continue;
                    }
                    Some(Ok(Message::Pong(_) | Message::Binary(_))) => continue,
                    _ => break,
                };
                let Ok(mut val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(Value::as_u64)
                    && let Some(delta) = pending_history.remove(&id)
                {
                    if let Some(entry_id) = history_target_entry(&val, delta) {
                        let msg = send_cmd(next_id, "Page.navigateToHistoryEntry", json!({ "entryId": entry_id }));
                        next_id += 1;
                        if !send_ws_timed(&mut sink, msg).await {
                            return CdpLoopExit::Disconnected;
                        }
                    }
                    continue;
                }
                if let Some(id) = val.get("id").and_then(Value::as_u64)
                    && let Some(reply) = pending_evals.remove(&id)
                {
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
                    continue;
                }
                if let Some(shot) = pending_shot.take_if(|s| val.get("id").and_then(Value::as_u64) == Some(s.id)) {
                    // 拖动、滚动、导航或重排前的截图已失效，连同它的错误/降级回包一并丢弃。
                    if !shot.is_current(motion_seq, nav_seq) {
                        refine_deadline.get_or_insert_with(|| Instant::now() + HI_RES_REFINE_DELAY);
                        continue;
                    }
                    // 只有之前被在途截图阻塞的补拍需要重新计时，不缩短持续动画的节流窗口。
                    if refine_deadline == Some(shot.sent_at + SHOT_GRACE) {
                        refine_deadline = Some(Instant::now() + HI_RES_REFINE_DELAY);
                    }
                    if let Some(err) = val.get("error") {
                        // 加载或单页渲染切换时也可能短暂截屏失败，必须给予页面完整的恢复窗口。
                        has_hi_res = false;
                        consecutive_shot_errors = consecutive_shot_errors.saturating_add(1);
                        tracing::warn!(
                            tab_id = %tab_id,
                            consecutive = consecutive_shot_errors,
                            error = %err,
                            "CDP Page.captureScreenshot 失败"
                        );
                        let first_err = *first_shot_error_at.get_or_insert_with(Instant::now);
                        if consecutive_shot_errors >= 3
                            && last_frame_at.is_some()
                            && first_err.elapsed() >= FIRST_FRAME_STALL_TIMEOUT
                        {
                            return CdpLoopExit::FrameUnavailable;
                        }
                        refine_deadline = Some(Instant::now() + Duration::from_millis(300));
                    } else if let Some(Value::String(data)) = val.pointer_mut("/result/data").map(Value::take) {
                        consecutive_shot_errors = 0;
                        first_shot_error_at = None;
                        if shot.hi_res && data.len() > MAX_HI_RES_WEBP_B64_BYTES {
                            // 超大相册页高分 WebP 过重时，自动回退一帧 JPEG 保持流畅。
                            let shot_id = next_id;
                            next_id += 1;
                            pending_shot = Some(PendingShot { id: shot_id, sent_at: Instant::now(), hi_res: false, ..shot });
                            if !send_ws_timed(
                                &mut sink,
                                send_cmd(shot_id, "Page.captureScreenshot", capture_screenshot_jpeg_params()),
                            ).await {
                                return CdpLoopExit::Disconnected;
                            }
                            continue;
                        }
                        if data.len() <= MAX_CDP_FRAME_BYTES {
                            let settled_at = Instant::now();
                            has_hi_res = true;
                            hi_res_at = Some(settled_at);
                            hi_res_motion_seq = motion_seq;
                            last_frame_at = Some(settled_at);
                            dedup.reset();
                            let fid = ephemeral_tx.as_ref().map(|_| ext::register_stream_emit(&mut frame_window, &mut next_frame_id, settled_at));
                            ext::publish_frame(&frames, &ctx, &mut dedup, ext::FramePayload { data, url: &cur_url, width: vp.width, height: vp.height, frame_id: fid });
                        } else {
                            refine_deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(300));
                        }
                    } else {
                        refine_deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(300));
                    }
                    continue;
                }
                if let Some(ref tx) = ephemeral_tx
                    && let Some(ev) = ext::handle_ext_cdp_message(&val, &tab_id, &mut pending_selects)
                {
                    ext::emit_overlay_event(tx, &session_id, ev);
                    continue;
                }
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "Input.dragIntercepted" {
                    // 静默吞掉已拦截的原生拖放事件，彻底杜绝触发宿主机 OS 级拖拽死锁。
                    continue;
                }
                if method == "Page.frameNavigated" {
                    let is_subframe = val
                        .pointer("/params/frame/parentId")
                        .and_then(Value::as_str)
                        .is_some();
                    if !is_subframe {
                        frames.invalidate(generation);
                        last_stream_emit_at = None;
                        nav_seq += 1;
                        cur_url = val.pointer("/params/frame/url").and_then(Value::as_str).unwrap_or_default().to_owned();
                        if last_frame_at.is_none() {
                            first_frame_deadline = Instant::now() + FIRST_FRAME_STALL_TIMEOUT;
                        }
                        has_hi_res = false;
                        refine_deadline = Some(Instant::now() + HI_RES_REFINE_DELAY);
                    }
                    continue;
                }
                if method == "Page.loadEventFired" {
                    has_hi_res = false;
                    pending_shot = None;
                    refine_deadline = Some(Instant::now() + HI_RES_REFINE_DELAY);
                    continue;
                }
                if method == "Page.screencastFrame" {
                    let Some(params) = val.get_mut("params") else {
                        continue;
                    };
                    let sid_num = params.get("sessionId").and_then(Value::as_i64).unwrap_or(0);
                    let ack = send_cmd(next_id, "Page.screencastFrameAck", json!({ "sessionId": sid_num }));
                    next_id += 1;
                    if !send_ws_timed(&mut sink, ack).await {
                        break;
                    }
                    let now = Instant::now();
                    // 即使一帧高清截图正在等待返回，后续真实画面变动也需要安排补拍。
                    if refine_deadline.is_none() {
                        let earliest = last_refine_sent_at
                            .map(|t| t + MIN_ANIM_REFINE_INTERVAL)
                            .unwrap_or(now);
                        refine_deadline = Some((now + HI_RES_REFINE_DELAY).max(earliest));
                    }
                    let in_motion = last_motion_at
                        .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_MOTION_WINDOW)
                        && motion_seq > hi_res_motion_seq;
                    if has_hi_res && !in_motion {
                        let hold = hi_res_at
                            .is_some_and(|t| now.saturating_duration_since(t) < HI_RES_HOLD_WINDOW);
                        let hover_grace = last_hover_at
                            .is_some_and(|t| now.saturating_duration_since(t) < MIN_ANIM_REFINE_INTERVAL);
                        if hold || hover_grace || pending_shot.is_some() {
                            // 高分帧刚落地、悬停微变或高清补拍在途时保留清晰帧，避免回糊闪烁。
                            continue;
                        }
                        // 超出短保护窗后页面主动发来新帧（弹窗/倒计时/动画），立刻放行不再冻屏。
                        has_hi_res = false;
                    }
                    if last_stream_emit_at
                        .is_some_and(|t| now.saturating_duration_since(t) < frame_window.min_frame_interval())
                    {
                        continue;
                    }
                    if ephemeral_tx.is_some() && !frame_window.can_send(now) {
                        continue;
                    }
                    if let Some(Value::String(data)) = params.get_mut("data").map(Value::take)
                        && data.len() <= MAX_CDP_FRAME_BYTES
                    {
                        let (width, height) = ext::parse_screencast_dims(params, vp.width, vp.height);
                        last_frame_at = Some(now);
                        last_stream_emit_at = Some(now);
                        consecutive_shot_errors = 0;
                        let fid = ephemeral_tx.as_ref().map(|_| ext::register_stream_emit(&mut frame_window, &mut next_frame_id, now));
                        ext::publish_frame(&frames, &ctx, &mut dedup, ext::FramePayload { data, url: &cur_url, width, height, frame_id: fid });
                    }
                }
            }
        }
    }
    if ctrl_rx.is_closed() {
        drop(peeked_ctrl);
        drop(ctrl_rx);
        drop(pending_evals);
        for msg in ext::run_cdp_loop_shutdown_msgs(next_id) {
            let _ = send_ws_timed(&mut sink, msg).await;
        }
        return CdpLoopExit::Normal;
    }
    CdpLoopExit::Disconnected
}

#[cfg(test)]
#[path = "web_stream_tests.rs"]
mod tests;
