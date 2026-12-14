//! CDP 实况推流循环：混合 screencast 与静止无损高分屏 PNG 补帧（交互跟手 + 静止锐利防回糊）。

use std::collections::HashMap;
use std::time::Duration;

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mesh_protocol::{Event, EventEnvelope, WebCdpInputEvent};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_cdp::{
    CdpViewport, EXTRACT_SELECTION_EXPR, MAX_HI_RES_WEBP_B64_BYTES,
    capture_screenshot_hi_res_params, capture_screenshot_jpeg_params, cdp_input_messages,
    device_metrics_params, screencast_params,
};

const MAX_CDP_FRAME_BYTES: usize = 4 * 1024 * 1024;
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// 交互或页面变动静止后补发一帧高分 WebP 的防抖窗口（避开连续滚动/输入停顿，杜绝滚到一半触发截屏卡顿）。
const HI_RES_REFINE_DELAY: Duration = Duration::from_millis(220);
/// 持续动画/加载页上两次高分 WebP 补帧的最小间隔，避免连拍阻塞合成器与中继带宽。
const MIN_ANIM_REFINE_INTERVAL: Duration = Duration::from_millis(900);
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
}

pub(super) enum CdpControl {
    Input(WebCdpInputEvent),
    Navigate(CdpNav),
    Resize(CdpViewport),
    ExtractSelection {
        reply: oneshot::Sender<Result<String, WorkspaceError>>,
    },
    Detach,
}

async fn send_ws_timed<S>(
    sink: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    msg: Message,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    matches!(
        tokio::time::timeout(WS_SEND_TIMEOUT, sink.send(msg)).await,
        Ok(Ok(()))
    )
}

pub(super) async fn run_cdp_loop<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
    mut ctrl_rx: mpsc::Receiver<CdpControl>,
    ephemeral_tx: broadcast::Sender<EventEnvelope>,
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

    let mut pending_shot_id: Option<u64> = Some(next_id + 4);
    let mut pending_shot_sent_at: Option<tokio::time::Instant> = Some(tokio::time::Instant::now());
    let mut pending_shot_is_hi_res = true;
    let mut pending_shot_motion_seq: u64 = 0;
    let mut pending_refine_after_shot = false;
    let mut peeked_ctrl: Option<CdpControl> = None;
    let mut pending_evals: HashMap<u64, oneshot::Sender<Result<String, WorkspaceError>>> =
        HashMap::new();
    let mut has_hi_res = false;
    let mut motion_seq: u64 = 0;
    let mut hi_res_motion_seq: u64 = 0;
    let mut ever_emitted_frame = false;
    let mut consecutive_shot_errors: u8 = 0;
    let mut last_frame_at: Option<tokio::time::Instant> = None;
    let mut last_motion_at: Option<tokio::time::Instant> = None;
    let mut last_front_at: Option<tokio::time::Instant> = Some(tokio::time::Instant::now());
    let mut last_refine_sent_at: Option<tokio::time::Instant> = None;
    let mut first_frame_deadline = tokio::time::Instant::now() + FIRST_FRAME_STALL_TIMEOUT;
    let mut refine_deadline: Option<tokio::time::Instant> = None;
    let init_msgs = [
        send_cmd(next_id, "Page.enable", json!({})),
        // 多标签页下必须先置顶激活目标页，否则 headless Chrome 处于 visibility:hidden 会阻塞鼠标/滚轮输入并停推 screencast。
        send_cmd(next_id + 1, "Page.bringToFront", json!({})),
        send_cmd(
            next_id + 2,
            "Emulation.setDeviceMetricsOverride",
            device_metrics_params(vp),
        ),
        send_cmd(next_id + 3, "Page.startScreencast", screencast_params(vp)),
        // 首帧直接抓高分屏 WebP（按真实 DPR 清晰渲染且体积比 PNG 小 5~8 倍）。
        send_cmd(
            next_id + 4,
            "Page.captureScreenshot",
            capture_screenshot_hi_res_params(),
        ),
    ];
    next_id += 5;
    for msg in init_msgs {
        if !send_ws_timed(&mut sink, msg).await {
            return CdpLoopExit::Disconnected;
        }
    }

    let mut cur_url = String::new();

    loop {
        let refine_sleep = async {
            if let Some(at) = refine_deadline {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = tokio::time::sleep_until(first_frame_deadline), if !ever_emitted_frame => {
                tracing::error!(
                    tab_id = %tab_id,
                    "CDP 页面未能返回首帧"
                );
                return CdpLoopExit::FrameUnavailable;
            }
            _ = refine_sleep => {
                refine_deadline = None;
                let now = tokio::time::Instant::now();
                if pending_shot_id.is_some()
                    && let Some(sent_at) = pending_shot_sent_at
                    && now.saturating_duration_since(sent_at) < Duration::from_millis(1500)
                {
                    pending_refine_after_shot = true;
                    // 绝不把定时器置空导致永久沉睡：若旧截屏卡住，宽限满 1.5s 后必定兜底重拍。
                    refine_deadline = Some(sent_at + Duration::from_millis(1500));
                    continue;
                }
                pending_refine_after_shot = false;
                let shot_id = next_id;
                next_id += 1;
                pending_shot_id = Some(shot_id);
                pending_shot_sent_at = Some(now);
                pending_shot_is_hi_res = true;
                pending_shot_motion_seq = motion_seq;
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
                // 断连时队列可能已满，Detach 入队失败后也要尽快停止，不能继续回放积压输入。
                let ctrl = if ctrl_rx.is_closed() && ctrl.is_none() { None } else { ctrl };
                match ctrl {
                    None | Some(CdpControl::Detach) => {
                        let _ = send_ws_timed(&mut sink, send_cmd(next_id, "Page.stopScreencast", json!({}))).await;
                        let _ = send_ws_timed(&mut sink, send_cmd(next_id + 1, "Emulation.clearDeviceMetricsOverride", json!({}))).await;
                        return CdpLoopExit::Normal;
                    }
                    Some(CdpControl::Resize(next_vp)) => {
                        if next_vp == vp {
                            continue;
                        }
                        vp = next_vp;
                        has_hi_res = false;
                        motion_seq = motion_seq.saturating_add(1);
                        refine_deadline = None;
                        last_front_at = Some(tokio::time::Instant::now());
                        let shot_id = next_id + 3;
                        pending_shot_id = Some(shot_id);
                        pending_shot_sent_at = Some(tokio::time::Instant::now());
                        pending_shot_is_hi_res = true;
                        pending_shot_motion_seq = motion_seq;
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
                        loop {
                            match ctrl_rx.try_recv() {
                                Ok(CdpControl::Input(WebCdpInputEvent::Wheel { x, y, delta_x, delta_y })) => {
                                    if let WebCdpInputEvent::Wheel {
                                        x: ref mut px,
                                        y: ref mut py,
                                        delta_x: ref mut pdx,
                                        delta_y: ref mut pdy,
                                    } = ev
                                    {
                                        *px = x;
                                        *py = y;
                                        *pdx = pdx.saturating_add(delta_x);
                                        *pdy = pdy.saturating_add(delta_y);
                                        continue;
                                    }
                                    peeked_ctrl = Some(CdpControl::Input(WebCdpInputEvent::Wheel { x, y, delta_x, delta_y }));
                                    break;
                                }
                                Ok(CdpControl::Input(WebCdpInputEvent::MouseMove { x, y, buttons })) => {
                                    if let WebCdpInputEvent::MouseMove {
                                        x: ref mut px,
                                        y: ref mut py,
                                        buttons: cur_b,
                                    } = ev
                                        && cur_b == buttons
                                    {
                                        *px = x;
                                        *py = y;
                                        continue;
                                    }
                                    peeked_ctrl = Some(CdpControl::Input(WebCdpInputEvent::MouseMove { x, y, buttons }));
                                    break;
                                }
                                Ok(other) => {
                                    peeked_ctrl = Some(other);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        let now = tokio::time::Instant::now();
                        let is_hover = matches!(ev, WebCdpInputEvent::MouseMove { buttons: 0, .. });
                        if !is_hover {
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
                            let msg = send_cmd(next_id, method, params);
                            next_id += 1;
                            if !send_ws_timed(&mut sink, msg).await {
                                return CdpLoopExit::Disconnected;
                            }
                        }
                    }
                    Some(CdpControl::ExtractSelection { reply }) => {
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
                        let now = tokio::time::Instant::now();
                        if !ever_emitted_frame {
                            first_frame_deadline = now + FIRST_FRAME_STALL_TIMEOUT;
                        }
                        has_hi_res = false;
                        motion_seq = motion_seq.saturating_add(1);
                        last_motion_at = Some(now);
                        last_front_at = Some(now);
                        pending_shot_id = None;
                        pending_shot_sent_at = None;
                        refine_deadline = Some(now + HI_RES_REFINE_DELAY);
                        let front = send_cmd(next_id, "Page.bringToFront", json!({}));
                        next_id += 1;
                        if !send_ws_timed(&mut sink, front).await {
                            return CdpLoopExit::Disconnected;
                        }
                        let (method, params) = match act {
                            CdpNav::Goto(url) => ("Page.navigate", json!({ "url": url })),
                            CdpNav::Reload => ("Page.reload", json!({})),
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
                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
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
                if pending_shot_id.is_some()
                    && val.get("id").and_then(Value::as_u64) == pending_shot_id
                {
                    pending_shot_id = None;
                    pending_shot_sent_at = None;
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
                        if consecutive_shot_errors >= 3
                            && last_frame_at.is_some_and(|at| at.elapsed() >= FIRST_FRAME_STALL_TIMEOUT)
                        {
                            return CdpLoopExit::FrameUnavailable;
                        }
                        refine_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(300));
                    } else if let Some(data) = val.pointer("/result/data").and_then(Value::as_str) {
                        consecutive_shot_errors = 0;
                        if pending_shot_is_hi_res && data.len() > MAX_HI_RES_WEBP_B64_BYTES {
                            // 超大相册页高分 WebP 过重时，自动回退一帧 JPEG 保持流畅。
                            let shot_id = next_id;
                            next_id += 1;
                            pending_shot_id = Some(shot_id);
                            pending_shot_sent_at = Some(tokio::time::Instant::now());
                            pending_shot_is_hi_res = false;
                            if !send_ws_timed(
                                &mut sink,
                                send_cmd(shot_id, "Page.captureScreenshot", capture_screenshot_jpeg_params()),
                            ).await {
                                return CdpLoopExit::Disconnected;
                            }
                            continue;
                        }
                        if data.len() <= MAX_CDP_FRAME_BYTES {
                            has_hi_res = true;
                            hi_res_motion_seq = hi_res_motion_seq.max(pending_shot_motion_seq);
                            ever_emitted_frame = true;
                            last_frame_at = Some(tokio::time::Instant::now());
                            let _ = ephemeral_tx.send(EventEnvelope {
                                seq: 0,
                                ts: Utc::now().timestamp_millis(),
                                session_id: Some(session_id.clone()),
                                event: Event::WebScreencastFrame {
                                    tab_id: tab_id.clone(),
                                    target_url: cur_url.clone(),
                                    title: String::new(),
                                    image_base64: data.to_owned(),
                                    width: vp.width,
                                    height: vp.height,
                                },
                            });
                        }
                    }
                    if pending_refine_after_shot {
                        pending_refine_after_shot = false;
                        refine_deadline = Some(tokio::time::Instant::now() + HI_RES_REFINE_DELAY);
                    }
                    continue;
                }
                let method = val.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "Page.frameNavigated" {
                    let is_subframe = val
                        .pointer("/params/frame/parentId")
                        .and_then(Value::as_str)
                        .is_some();
                    if !is_subframe
                        && let Some(u) = val.pointer("/params/frame/url").and_then(Value::as_str)
                    {
                        cur_url = u.to_owned();
                        if !ever_emitted_frame {
                            first_frame_deadline = tokio::time::Instant::now() + FIRST_FRAME_STALL_TIMEOUT;
                        }
                        has_hi_res = false;
                        refine_deadline = Some(tokio::time::Instant::now() + HI_RES_REFINE_DELAY);
                    }
                    continue;
                }
                if method == "Page.loadEventFired" {
                    has_hi_res = false;
                    pending_shot_id = None;
                    pending_shot_sent_at = None;
                    refine_deadline = Some(tokio::time::Instant::now() + HI_RES_REFINE_DELAY);
                    continue;
                }
                if method == "Page.screencastFrame" {
                    let Some(params) = val.get("params") else {
                        continue;
                    };
                    let sid_num = params.get("sessionId").and_then(Value::as_i64).unwrap_or(0);
                    let ack = send_cmd(next_id, "Page.screencastFrameAck", json!({ "sessionId": sid_num }));
                    next_id += 1;
                    if !send_ws_timed(&mut sink, ack).await {
                        break;
                    }
                    let now = tokio::time::Instant::now();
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
                        // 当前交互后已锁定无损高清帧，不再拿迟到的 screencast 帧覆盖回糊，交由 refine 刷新。
                        continue;
                    }
                    if let Some(data) = params.get("data").and_then(Value::as_str)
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
                        ever_emitted_frame = true;
                        last_frame_at = Some(tokio::time::Instant::now());
                        consecutive_shot_errors = 0;
                        let _ = ephemeral_tx.send(EventEnvelope {
                            seq: 0,
                            ts: Utc::now().timestamp_millis(),
                            session_id: Some(session_id.clone()),
                            event: Event::WebScreencastFrame {
                                tab_id: tab_id.clone(),
                                target_url: cur_url.clone(),
                                title: String::new(),
                                image_base64: data.to_owned(),
                                width,
                                height,
                            },
                        });
                    }
                }
            }
        }
    }
    CdpLoopExit::Disconnected
}

#[cfg(test)]
#[path = "web_stream_tests.rs"]
mod tests;
