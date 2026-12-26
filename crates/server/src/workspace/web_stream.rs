//! CDP 实况推流循环：有状态 `CdpStreamLoop<S>` 混合 screencast 与静止高分屏 WebP 补帧。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{Sink, SinkExt, StreamExt};
#[cfg(test)]
use mesh_protocol::{Event, EventEnvelope};
use mesh_protocol::{WebCdpInputEvent, WebCdpNavAction};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_cdp::{
    CdpViewport, MAX_HI_RES_WEBP_B64_BYTES, capture_screenshot_hi_res_params,
    capture_screenshot_jpeg_params,
};
use crate::workspace::web_window::history_target_entry;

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

/// 推流控制指令（供网关与测试统一向 `WebPreviewManager::cdp_control` 投递）。
pub enum CdpControl {
    Input(WebCdpInputEvent),
    Navigate(WebCdpNavAction),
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
pub(in crate::workspace) use ext::{CdpLoopCtx, TargetStreamLease};
use ext::{FramePayload, FrameStreamState, PendingShot, SelectProbeEntry};
pub(crate) use frames::WebFrames;

pub(super) async fn send_ws_timed(sink: &mut (impl Sink<Message> + Unpin), msg: Message) -> bool {
    matches!(
        tokio::time::timeout(WS_SEND_TIMEOUT, sink.send(msg)).await,
        Ok(Ok(()))
    )
}

struct CdpStreamLoop<S> {
    sink: S,
    frames: Arc<WebFrames>,
    ctx: CdpLoopCtx,
    vp: CdpViewport,
    next_id: u64,
    stream_state: FrameStreamState,
    pending_selects: HashMap<u64, SelectProbeEntry>,
    pending_evals: HashMap<u64, oneshot::Sender<Result<String, WorkspaceError>>>,
    pending_history: HashMap<u64, i64>,
    pending_shot: Option<PendingShot>,
    nav_seq: u64,
    has_hi_res: bool,
    hi_res_at: Option<Instant>,
    last_hover_at: Option<Instant>,
    motion_seq: u64,
    hi_res_motion_seq: u64,
    consecutive_shot_errors: u8,
    first_shot_error_at: Option<Instant>,
    last_frame_at: Option<Instant>,
    last_stream_emit_at: Option<Instant>,
    last_motion_at: Option<Instant>,
    last_front_at: Option<Instant>,
    last_refine_sent_at: Option<Instant>,
    first_frame_deadline: Instant,
    refine_deadline: Option<Instant>,
    open_dialogs: u32,
    dialog_handled: bool,
    active_file_chooser: Option<u64>,
    cur_url: String,
}

impl<S: Sink<Message> + Unpin> CdpStreamLoop<S> {
    fn dialog_open(&self) -> bool {
        self.open_dialogs > 0
    }

    fn new(sink: S, frames: Arc<WebFrames>, ctx: CdpLoopCtx) -> Self {
        let now = Instant::now();
        let vp = ctx.viewport.clamped();
        let stream_state = FrameStreamState::new(ctx.interactive);
        Self {
            sink,
            frames,
            ctx,
            vp,
            next_id: 1,
            stream_state,
            pending_selects: HashMap::new(),
            pending_evals: HashMap::new(),
            pending_history: HashMap::new(),
            pending_shot: None,
            nav_seq: 0,
            has_hi_res: false,
            hi_res_at: None,
            last_hover_at: None,
            motion_seq: 0,
            hi_res_motion_seq: 0,
            consecutive_shot_errors: 0,
            first_shot_error_at: None,
            last_frame_at: None,
            last_stream_emit_at: None,
            last_motion_at: None,
            last_front_at: Some(now),
            last_refine_sent_at: None,
            first_frame_deadline: now + FIRST_FRAME_STALL_TIMEOUT,
            refine_deadline: None,
            open_dialogs: 0,
            dialog_handled: false,
            active_file_chooser: None,
            cur_url: String::new(),
        }
    }

    async fn trigger_refine_shot(&mut self) -> Option<CdpLoopExit> {
        self.refine_deadline = None;
        if self.dialog_open() {
            return None;
        }
        let now = Instant::now();
        if let Some(shot) = &self.pending_shot
            && shot.is_current(self.motion_seq, self.nav_seq)
            && now < shot.sent_at + SHOT_GRACE
        {
            self.refine_deadline = Some(shot.sent_at + SHOT_GRACE);
            return None;
        }
        let Some(shot_id) = self
            .send_cmd("Page.captureScreenshot", capture_screenshot_hi_res_params())
            .await
        else {
            return Some(CdpLoopExit::Disconnected);
        };
        self.pending_shot = Some(PendingShot::new(shot_id, self.motion_seq, self.nav_seq));
        self.last_refine_sent_at = Some(now);
        None
    }

    async fn handle_cdp_text(&mut self, text: &str) -> Option<CdpLoopExit> {
        let Ok(mut val) = serde_json::from_str::<Value>(text) else {
            return None;
        };
        if let Some(id) = val.get("id").and_then(Value::as_u64) {
            if let Some(delta) = self.pending_history.remove(&id) {
                if let Some(entry_id) = history_target_entry(&val, delta)
                    && self
                        .send_cmd(
                            "Page.navigateToHistoryEntry",
                            json!({ "entryId": entry_id }),
                        )
                        .await
                        .is_none()
                {
                    return Some(CdpLoopExit::Disconnected);
                }
                return None;
            }
            if let Some(reply) = self.pending_evals.remove(&id) {
                ext::complete_eval_reply(&val, reply);
                return None;
            }
            if let Some(shot) = self.pending_shot.take_if(|s| s.id == id) {
                return self.handle_shot_reply(shot, &mut val).await;
            }
        }
        match val.get("method").and_then(Value::as_str) {
            Some("Page.javascriptDialogOpening") => {
                // 仅在事件参数合法可解析时才置位 dialog_open，防止畸形事件永久冻结截屏与首帧超时。
                let parsed = val.get("params").and_then(|p| {
                    crate::workspace::web_dialog::parse_js_dialog_opening(&self.ctx.tab_id, p)
                });
                if let Some(ev) = parsed {
                    self.open_dialogs = self.open_dialogs.saturating_add(1);
                    self.dialog_handled = false;
                    self.refine_deadline = None;
                    if self.ctx.interactive {
                        self.push_ext_event(ev);
                    }
                } else {
                    tracing::warn!(tab_id = %self.ctx.tab_id, "忽略畸形 Page.javascriptDialogOpening 事件");
                }
                return None;
            }
            Some("Page.javascriptDialogClosed") => {
                let was_open = self.dialog_open();
                self.open_dialogs = self.open_dialogs.saturating_sub(1);
                self.dialog_handled = false;
                if was_open && !self.dialog_open() {
                    self.frames.clear_dialogs(self.ctx.generation);
                    let now = Instant::now();
                    if self.last_frame_at.is_none() {
                        self.first_frame_deadline = now + FIRST_FRAME_STALL_TIMEOUT;
                    }
                    self.consecutive_shot_errors = 0;
                    self.first_shot_error_at = None;
                    self.pending_shot = None;
                    self.refine_deadline = Some(if self.last_frame_at.is_none() {
                        now
                    } else {
                        now + HI_RES_REFINE_DELAY
                    });
                }
                return None;
            }
            _ => {}
        }
        if self.handle_ext_event(&val) {
            return None;
        }
        let method = val.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "Input.dragIntercepted" => None,
            "Page.frameNavigated" => {
                if val
                    .pointer("/params/frame/parentId")
                    .and_then(Value::as_str)
                    .is_none()
                {
                    self.open_dialogs = 0;
                    self.dialog_handled = false;
                    self.active_file_chooser = None;
                    self.consecutive_shot_errors = 0;
                    self.first_shot_error_at = None;
                    self.frames.clear_dialogs(self.ctx.generation);
                    self.reset_view_transition(true, false);
                    self.nav_seq += 1;
                    self.cur_url = val
                        .pointer("/params/frame/url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let now = Instant::now();
                    if self.last_frame_at.is_none() {
                        self.first_frame_deadline = now + FIRST_FRAME_STALL_TIMEOUT;
                    }
                    self.refine_deadline = Some(now + HI_RES_REFINE_DELAY);
                }
                None
            }
            "Page.loadEventFired" => {
                self.has_hi_res = false;
                self.pending_shot = None;
                self.refine_deadline = Some(Instant::now() + HI_RES_REFINE_DELAY);
                None
            }
            "Page.screencastFrame" => self.handle_screencast_frame(&mut val).await,
            _ => None,
        }
    }

    fn handle_unusable_shot(&mut self, reason: &str, bytes: usize) -> Option<CdpLoopExit> {
        if self.dialog_open() {
            self.refine_deadline = None;
            return None;
        }
        self.consecutive_shot_errors = self.consecutive_shot_errors.saturating_add(1);
        let first_err = *self.first_shot_error_at.get_or_insert_with(Instant::now);
        if self.consecutive_shot_errors >= 3 {
            tracing::warn!(
                tab_id = %self.ctx.tab_id,
                consecutive = self.consecutive_shot_errors,
                bytes,
                "{reason}"
            );
            if self.last_frame_at.is_none() && first_err.elapsed() >= FIRST_FRAME_STALL_TIMEOUT {
                return Some(CdpLoopExit::FrameUnavailable);
            }
            if self.last_frame_at.is_some() {
                self.has_hi_res = true;
                self.hi_res_motion_seq = self.motion_seq;
                self.consecutive_shot_errors = 0;
                self.first_shot_error_at = None;
                return None;
            }
        }
        self.refine_deadline
            .get_or_insert_with(|| Instant::now() + Duration::from_millis(300));
        None
    }

    async fn handle_shot_reply(
        &mut self,
        shot: PendingShot,
        val: &mut Value,
    ) -> Option<CdpLoopExit> {
        if !shot.is_current(self.motion_seq, self.nav_seq) {
            self.refine_deadline
                .get_or_insert_with(|| Instant::now() + HI_RES_REFINE_DELAY);
            return None;
        }
        if self.refine_deadline == Some(shot.sent_at + SHOT_GRACE) {
            self.refine_deadline = Some(Instant::now() + HI_RES_REFINE_DELAY);
        }
        if let Some(err) = val.get("error") {
            if self.dialog_open() {
                self.refine_deadline = None;
                return None;
            }
            self.has_hi_res = false;
            self.consecutive_shot_errors = self.consecutive_shot_errors.saturating_add(1);
            tracing::warn!(
                tab_id = %self.ctx.tab_id,
                consecutive = self.consecutive_shot_errors,
                error = %err,
                "CDP Page.captureScreenshot 失败"
            );
            let first_err = *self.first_shot_error_at.get_or_insert_with(Instant::now);
            if self.consecutive_shot_errors >= 3 {
                if self.last_frame_at.is_none() && first_err.elapsed() >= FIRST_FRAME_STALL_TIMEOUT
                {
                    return Some(CdpLoopExit::FrameUnavailable);
                }
                if self.last_frame_at.is_some() {
                    // 健康实况流静止补帧连续报错不应误杀整条推流，重置计数后退避重试。
                    self.consecutive_shot_errors = 0;
                    self.first_shot_error_at = None;
                    self.refine_deadline = Some(Instant::now() + SHOT_GRACE);
                    return None;
                }
            }
            self.refine_deadline = Some(Instant::now() + Duration::from_millis(300));
            return None;
        }
        let Some(Value::String(data)) = val.pointer_mut("/result/data").map(Value::take) else {
            return self.handle_unusable_shot(
                "CDP Page.captureScreenshot 连续返回空数据，停止补帧重试",
                0,
            );
        };
        if shot.hi_res && data.len() > MAX_HI_RES_WEBP_B64_BYTES {
            let Some(shot_id) = self
                .send_cmd("Page.captureScreenshot", capture_screenshot_jpeg_params())
                .await
            else {
                return Some(CdpLoopExit::Disconnected);
            };
            self.pending_shot = Some(PendingShot {
                id: shot_id,
                sent_at: Instant::now(),
                hi_res: false,
                ..shot
            });
            return None;
        }
        if data.len() <= MAX_CDP_FRAME_BYTES {
            self.consecutive_shot_errors = 0;
            self.first_shot_error_at = None;
            let settled_at = Instant::now();
            self.has_hi_res = true;
            self.hi_res_at = Some(settled_at);
            self.hi_res_motion_seq = self.motion_seq;
            self.last_frame_at = Some(settled_at);
            self.stream_state.dedup.reset();
            let (width, height) = (self.vp.width, self.vp.height);
            self.publish_frame(
                settled_at,
                FramePayload {
                    data,
                    width,
                    height,
                },
            );
            None
        } else {
            self.handle_unusable_shot("CDP 补帧截图持续超出 4 MiB 上限，停止补帧重试", data.len())
        }
    }

    async fn handle_screencast_frame(&mut self, val: &mut Value) -> Option<CdpLoopExit> {
        let params = val.get_mut("params")?;
        if let Some(sid_num) = params.get("sessionId").and_then(Value::as_i64)
            && self
                .send_cmd("Page.screencastFrameAck", json!({ "sessionId": sid_num }))
                .await
                .is_none()
        {
            return Some(CdpLoopExit::Disconnected);
        }
        let now = Instant::now();
        if self.refine_deadline.is_none() {
            let earliest = self
                .last_refine_sent_at
                .map(|t| t + MIN_ANIM_REFINE_INTERVAL)
                .unwrap_or(now);
            self.refine_deadline = Some((now + HI_RES_REFINE_DELAY).max(earliest));
        }
        let in_motion = self
            .last_motion_at
            .is_some_and(|t| now.saturating_duration_since(t) < ACTIVE_MOTION_WINDOW)
            && self.motion_seq > self.hi_res_motion_seq;
        if self.has_hi_res && !in_motion {
            let hold = self
                .hi_res_at
                .is_some_and(|t| now.saturating_duration_since(t) < HI_RES_HOLD_WINDOW);
            let hover_grace = self
                .last_hover_at
                .is_some_and(|t| now.saturating_duration_since(t) < MIN_ANIM_REFINE_INTERVAL);
            if hold || hover_grace || self.pending_shot.is_some() {
                return None;
            }
            self.has_hi_res = false;
        }
        if self.last_stream_emit_at.is_some_and(|t| {
            now.saturating_duration_since(t) < self.stream_state.window.min_frame_interval()
        }) {
            return None;
        }
        if self.ctx.interactive {
            let allowed = self.stream_state.window.can_send(now);
            if !self.sync_quality_if_needed().await {
                return Some(CdpLoopExit::Disconnected);
            }
            if !allowed {
                return None;
            }
        }
        if let Some(Value::String(data)) = params.get_mut("data").map(Value::take)
            && data.len() <= MAX_CDP_FRAME_BYTES
        {
            let (width, height) = ext::parse_screencast_dims(params, self.vp.width, self.vp.height);
            self.last_frame_at = Some(now);
            self.consecutive_shot_errors = 0;
            self.first_shot_error_at = None;
            if self.publish_frame(
                now,
                FramePayload {
                    data,
                    width,
                    height,
                },
            ) {
                self.last_stream_emit_at = Some(now);
            }
        }
        None
    }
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
    let (sink, mut stream) = ws.split();
    let mut state = CdpStreamLoop::new(sink, frames, ctx);
    let mut peeked_ctrl: Option<CdpControl> = None;
    if let Err(exit) = state.apply_viewport(true, &ctrl_rx).await {
        return exit;
    }

    loop {
        if ctrl_rx.is_closed() {
            break;
        }
        let refine_sleep = async {
            if let Some(at) = state.refine_deadline {
                tokio::time::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = tokio::time::sleep_until(state.first_frame_deadline), if state.last_frame_at.is_none() && !state.dialog_open() => {
                tracing::error!(tab_id = %state.ctx.tab_id, "CDP 页面未能返回首帧");
                return CdpLoopExit::FrameUnavailable;
            }
            _ = refine_sleep => {
                if let Some(exit) = state.trigger_refine_shot().await {
                    return exit;
                }
            }
            ctrl = async {
                if let Some(c) = peeked_ctrl.take() { Some(c) } else { ctrl_rx.recv().await }
            } => {
                if ctrl_rx.is_closed() { break; }
                let Some(ctrl) = ctrl else { break; };
                if let Err(exit) = state.handle_control(ctrl, &mut ctrl_rx, &mut peeked_ctrl).await {
                    if matches!(exit, CdpLoopExit::Normal) { break; }
                    return exit;
                }
            }
            frame = stream.next() => {
                let text = match frame {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Ping(payload))) => {
                        if !send_ws_timed(&mut state.sink, Message::Pong(payload)).await { break; }
                        continue;
                    }
                    Some(Ok(Message::Pong(_) | Message::Binary(_))) => continue,
                    _ => break,
                };
                if let Some(exit) = state.handle_cdp_text(&text).await {
                    if matches!(exit, CdpLoopExit::Disconnected) { break; }
                    return exit;
                }
            }
        }
    }
    if ctrl_rx.is_closed() {
        drop(peeked_ctrl);
        drop(ctrl_rx);
        state.shutdown().await;
        return CdpLoopExit::Normal;
    }
    CdpLoopExit::Disconnected
}

#[cfg(test)]
#[path = "web_stream_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "web_bug_tests.rs"]
mod bug_tests;
