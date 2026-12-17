//! CDP 实况推流循环：混合 screencast 与静止高分屏 WebP 补帧（交互跟手 + 静止锐利防回糊）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mesh_protocol::{Event, EventEnvelope, WebCdpInputEvent};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_cdp::{
    CdpViewport, EXTRACT_SELECTION_EXPR, MAX_HI_RES_WEBP_B64_BYTES,
    capture_screenshot_hi_res_params, capture_screenshot_jpeg_params, cdp_input_messages,
    device_metrics_params, merge_input, screencast_params,
};
use crate::workspace::web_window::history_target_entry;

const MAX_PENDING_EVALS: usize = 32;
const MAX_CDP_FRAME_BYTES: usize = 4 * 1024 * 1024;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const SHOT_GRACE: Duration = Duration::from_millis(1500);
/// 交互或页面变动静止后补发一帧高分 WebP 的防抖窗口（避开连续滚动/输入停顿，杜绝滚到一半触发截屏卡顿）。
const HI_RES_REFINE_DELAY: Duration = Duration::from_millis(220);
/// 持续动画/加载页上两次高分 WebP 补帧的最小间隔，兼顾清晰度与合成器负担。
const MIN_ANIM_REFINE_INTERVAL: Duration = Duration::from_millis(650);
/// 高分 WebP 刚落地后的短保护窗：屏蔽上一轮运动迟到的旧 screencast 帧，超时后真实页面变化立即放行不冻屏。
const HI_RES_HOLD_WINDOW: Duration = Duration::from_millis(350);
/// 运动态 screencast 最小推帧间隔（≤ 20 fps），防止 60fps 大图连发把 Tauri WebView IPC 队列打爆。
const MIN_STREAM_FRAME_INTERVAL: Duration = Duration::from_millis(50);
/// 用户交互后的高速运动窗口：窗口内直接推轻量 screencast 保证跟手，高分 WebP 落地后锁定防迟到帧回糊。
const ACTIVE_MOTION_WINDOW: Duration = Duration::from_millis(450);
/// 节流 `Page.bringToFront` 的最小间隔，避免每次按键/滚动都触发额外的标签激活往返。
const BRING_TO_FRONT_INTERVAL: Duration = Duration::from_secs(3);

/// 首帧截屏无任何响应时的合成器卡死判定超时（超过即触发无界面 Chrome 自愈重启）。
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
}

#[path = "web_frames.rs"]
mod frames;
pub(crate) use frames::WebFrames;

struct PendingShot {
    id: u64,
    sent_at: Instant,
    hi_res: bool,
    motion_seq: u64,
    nav_seq: u64,
}

impl PendingShot {
    fn is_current(&self, motion_seq: u64, nav_seq: u64) -> bool {
        self.motion_seq == motion_seq && self.nav_seq == nav_seq
    }

    fn new(id: u64, motion_seq: u64, nav_seq: u64) -> Self {
        Self {
            id,
            sent_at: Instant::now(),
            hi_res: true,
            motion_seq,
            nav_seq,
        }
    }
}

pub(super) async fn send_ws_timed(
    sink: &mut (impl futures_util::Sink<Message> + Unpin),
    msg: Message,
) -> bool {
    matches!(
        tokio::time::timeout(WS_SEND_TIMEOUT, sink.send(msg)).await,
        Ok(Ok(()))
    )
}

pub(super) async fn run_cdp_loop<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    mut ctrl_rx: mpsc::Receiver<CdpControl>,
    frames: Arc<WebFrames>,
    generation: u64,
    session_id: String,
    tab_id: String,
    mut vp: CdpViewport,
) -> CdpLoopExit
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut sink, mut stream) = ws.split();
    let mut next_id: u64 = 1;
    let send_cmd = |id: u64, method: &str, params: Value| {
        Message::Text(
            json!({ "id": id, "method": method, "params": params })
                .to_string()
                .into(),
        )
    };

    let emit = |data: String, url: &str, width, height| {
        frames.publish(
            generation,
            EventEnvelope {
                seq: 0,
                ts: Utc::now().timestamp_millis(),
                session_id: Some(session_id.clone()),
                event: Event::WebScreencastFrame {
                    tab_id: tab_id.clone(),
                    target_url: url.to_owned(),
                    title: String::new(),
                    image_base64: data,
                    width,
                    height,
                },
            },
        );
    };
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
        // 拦截原生拖放，彻底杜绝模拟拖动触发 macOS CoreDrag/keyThief 锁死整台宿主机键鼠。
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
        send_cmd(next_id + 4, "Page.startScreencast", screencast_params(vp)),
        send_cmd(
            next_id + 5,
            "Page.captureScreenshot",
            capture_screenshot_hi_res_params(),
        ),
    ];
    next_id += 6;
    for msg in init_msgs {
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
                    Some(CdpControl::Resize(next_vp)) => {
                        if next_vp == vp {
                            continue;
                        }
                        vp = next_vp;
                        frames.invalidate(generation);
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
                            send_cmd(next_id + 2, "Page.startScreencast", screencast_params(vp)),
                            send_cmd(shot_id, "Page.captureScreenshot", capture_screenshot_hi_res_params()),
                        ];
                        next_id += 4;
                        for msg in resize_msgs {
                            if !send_ws_timed(&mut sink, msg).await {
                                return CdpLoopExit::Disconnected;
                            }
                        }
                    }
                    Some(CdpControl::Input(mut ev)) => {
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
                        for (method, params) in cdp_input_messages(ev) {
                            if ctrl_rx.is_closed() { break; }
                            let msg = send_cmd(next_id, method, params);
                            next_id += 1;
                            if !send_ws_timed(&mut sink, msg).await {
                                return CdpLoopExit::Disconnected;
                            }
                        }
                    }
                    Some(CdpControl::ExtractSelection { reply }) => {
                        pending_evals.retain(|_, sender| !sender.is_closed());
                        if reply.is_closed() { continue; }
                        if pending_evals.len() >= MAX_PENDING_EVALS {
                            let _ = reply.send(Err(WorkspaceError::Io("提取页面文本请求过多".into())));
                            continue;
                        }
                        let eval_id = next_id;
                        next_id += 1;
                        pending_evals.insert(eval_id, reply);
                        let msg = send_cmd(
                            eval_id,
                            "Runtime.evaluate",
                            json!({
                                "expression": EXTRACT_SELECTION_EXPR,
                                "returnByValue": true,
                            }),
                        );
                        if !send_ws_timed(&mut sink, msg).await {
                            if let Some(tx) = pending_evals.remove(&eval_id) {
                                let _ = tx.send(Err(WorkspaceError::Io("CDP 连接已断开".into())));
                            }
                            return CdpLoopExit::Disconnected;
                        }
                    }
                    Some(CdpControl::Navigate(act)) => {
                        let now = Instant::now();
                        if last_frame_at.is_none() {
                            first_frame_deadline = now + FIRST_FRAME_STALL_TIMEOUT;
                        }
                        frames.invalidate(generation);
                        has_hi_res = false;
                        last_stream_emit_at = None;
                        motion_seq = motion_seq.saturating_add(1);
                        last_motion_at = Some(now);
                        last_front_at = Some(now);
                        pending_shot = None;
                        refine_deadline = Some(now + HI_RES_REFINE_DELAY);
                        let front = send_cmd(next_id, "Page.bringToFront", json!({}));
                        next_id += 1;
                        if !send_ws_timed(&mut sink, front).await {
                            return CdpLoopExit::Disconnected;
                        }
                        if ctrl_rx.is_closed() { break; }
                        let (method, params) = match act {
                            CdpNav::Goto(url) => ("Page.navigate", json!({ "url": url })),
                            CdpNav::Reload => ("Page.reload", json!({})),
                            CdpNav::Back => {
                                pending_history.insert(next_id, -1);
                                ("Page.getNavigationHistory", json!({}))
                            }
                            CdpNav::Forward => {
                                pending_history.insert(next_id, 1);
                                ("Page.getNavigationHistory", json!({}))
                            }
                        };
                        let msg = send_cmd(next_id, method, params);
                        next_id += 1;
                        if !send_ws_timed(&mut sink, msg).await {
                            return CdpLoopExit::Disconnected;
                        }
                    }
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
                            emit(data, &cur_url, vp.width, vp.height);
                        } else {
                            refine_deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(300));
                        }
                    } else {
                        refine_deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(300));
                    }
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
                        .is_some_and(|t| now.saturating_duration_since(t) < MIN_STREAM_FRAME_INTERVAL)
                    {
                        continue;
                    }
                    if let Some(Value::String(data)) = params.get_mut("data").map(Value::take)
                        && data.len() <= MAX_CDP_FRAME_BYTES
                    {
                        let width = params
                            .pointer("/metadata/deviceWidth")
                            .and_then(Value::as_u64)
                            .unwrap_or(vp.width as u64) as u32;
                        let height = params
                            .pointer("/metadata/deviceHeight")
                            .and_then(Value::as_u64)
                            .unwrap_or(vp.height as u64) as u32;
                        last_frame_at = Some(now);
                        last_stream_emit_at = Some(now);
                        consecutive_shot_errors = 0;
                        emit(data, &cur_url, width, height);
                    }
                }
            }
        }
    }
    if ctrl_rx.is_closed() {
        drop(peeked_ctrl);
        drop(ctrl_rx);
        drop(pending_evals);
        let _ = send_ws_timed(
            &mut sink,
            send_cmd(next_id, "Page.stopScreencast", json!({})),
        )
        .await;
        let _ = send_ws_timed(
            &mut sink,
            send_cmd(
                next_id + 1,
                "Emulation.clearDeviceMetricsOverride",
                json!({}),
            ),
        )
        .await;
        return CdpLoopExit::Normal;
    }
    CdpLoopExit::Disconnected
}

#[cfg(test)]
#[path = "web_stream_tests.rs"]
mod tests;
