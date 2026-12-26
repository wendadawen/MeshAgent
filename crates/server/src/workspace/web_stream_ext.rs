//! `CdpStreamLoop<S>` 扩展方法：视口初始化/重排、控制指令分发、无头弹窗/选区/文件选择与帧发布。

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use chrono::Utc;
use futures_util::Sink;
use mesh_protocol::{Event, EventEnvelope, WebCdpInputEvent, WebCdpNavAction};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use super::{
    BRING_TO_FRONT_INTERVAL, CdpControl, CdpLoopExit, CdpStreamLoop, FIRST_FRAME_STALL_TIMEOUT,
    HI_RES_REFINE_DELAY, send_ws_timed,
};
use crate::workspace::traits::WorkspaceError;
use crate::workspace::web_cdp::{
    CdpViewport, EXTRACT_SELECTION_EXPR, capture_screenshot_hi_res_params, cdp_input_messages,
    device_metrics_params, merge_input, screencast_params_with_quality,
};
use crate::workspace::web_control::{AdaptiveFrameWindow, FrameDedup};
use crate::workspace::web_dialog::{
    build_apply_select_expr, build_select_probe_expr, handle_js_dialog_params,
    parse_file_chooser_intercepted, parse_js_dialog_opening, parse_select_probe_result,
    set_file_input_files_params,
};

pub(super) const MAX_PENDING_EVALS: usize = 32;
const MAX_PENDING_HISTORY: usize = 16;

pub(super) struct SelectProbeEntry {
    pub(super) x: i32,
    pub(super) y: i32,
}

/// 同一 `target_id` 上活跃/待附着实况流的引用计数租约，防止旧流退出时打断同页新流或其他端流。
pub(in crate::workspace) struct TargetStreamLease {
    counts: Arc<StdMutex<HashMap<String, usize>>>,
    target_id: String,
    released: bool,
}

impl TargetStreamLease {
    pub(in crate::workspace) fn acquire(
        counts: &Arc<StdMutex<HashMap<String, usize>>>,
        target_id: &str,
    ) -> Self {
        let mut map = crate::util::lock_unpoisoned(counts);
        *map.entry(target_id.to_owned()).or_insert(0) += 1;
        Self {
            counts: Arc::clone(counts),
            target_id: target_id.to_owned(),
            released: false,
        }
    }

    /// 查询当前租约是否为同 `target_id` 的唯一持有者（不提前释放计数）。
    pub(super) fn is_only_holder(&self) -> bool {
        if self.released {
            return false;
        }
        let map = crate::util::lock_unpoisoned(&self.counts);
        matches!(map.get(&self.target_id), Some(&count) if count == 1)
    }

    /// 释放当前流租约并返回是否已无同 `target_id` 的其他活跃/待附着流。
    pub(super) fn release_and_is_last(&mut self) -> bool {
        if self.released {
            return false;
        }
        self.released = true;
        let mut map = crate::util::lock_unpoisoned(&self.counts);
        match map.get_mut(&self.target_id) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            _ => {
                map.remove(&self.target_id);
                true
            }
        }
    }
}

impl Drop for TargetStreamLease {
    fn drop(&mut self) {
        let _ = self.release_and_is_last();
    }
}

/// 实况推流循环上下文参数（避免超长参数列表）。
pub(in crate::workspace) struct CdpLoopCtx {
    pub(in crate::workspace) generation: u64,
    pub(in crate::workspace) session_id: String,
    pub(in crate::workspace) tab_id: String,
    pub(in crate::workspace) viewport: CdpViewport,
    pub(in crate::workspace) interactive: bool,
    pub(in crate::workspace) target_stream_lease: Option<TargetStreamLease>,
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

pub(super) struct FramePayload {
    pub(super) data: String,
    pub(super) width: u32,
    pub(super) height: u32,
}

/// 推流循环内的去重、自适应帧窗与画质状态集合。
pub(super) struct FrameStreamState {
    pub(super) window: AdaptiveFrameWindow,
    pub(super) applied_quality: u8,
    pub(super) dedup: FrameDedup,
    next_frame_id: u64,
    track_window: bool,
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

    pub(super) fn reset_for_transition(&mut self, reset_dedup: bool) {
        self.window.reset_in_flight();
        if reset_dedup {
            self.dedup.reset();
        }
    }
}

impl<S: Sink<Message> + Unpin> CdpStreamLoop<S> {
    /// 递增请求 ID 并发送单条 CDP JSON-RPC 文本帧。
    pub(super) async fn send_cmd(&mut self, method: &str, params: Value) -> Option<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = Message::Text(
            json!({ "id": id, "method": method, "params": params })
                .to_string()
                .into(),
        );
        send_ws_timed(&mut self.sink, msg).await.then_some(id)
    }

    /// 统一初始化与视口重排所需的 CDP 指令序列，并记录高分补帧 ID。
    pub(super) async fn apply_viewport(
        &mut self,
        init: bool,
        ctrl_rx: &mpsc::Receiver<CdpControl>,
    ) -> Result<(), CdpLoopExit> {
        let mut cmds: Vec<(&str, Value)> = Vec::with_capacity(8);
        if init {
            cmds.push(("Page.enable", json!({})));
            cmds.push(("Input.setInterceptDrags", json!({ "enabled": true })));
        }
        cmds.push(("Page.bringToFront", json!({})));
        cmds.push((
            "Emulation.setDeviceMetricsOverride",
            device_metrics_params(self.vp),
        ));
        cmds.push((
            "Page.startScreencast",
            screencast_params_with_quality(self.vp, self.stream_state.applied_quality),
        ));
        // JS 弹窗打开期间禁止下发 Page.captureScreenshot，避免 Resize 触发阻塞截屏。
        if !self.dialog_open {
            cmds.push(("Page.captureScreenshot", capture_screenshot_hi_res_params()));
        }
        if init && self.ctx.interactive {
            cmds.push(("DOM.enable", json!({})));
            cmds.push((
                "Page.setInterceptFileChooserDialog",
                json!({ "enabled": true }),
            ));
        }
        let mut shot_id = 0_u64;
        for (method, params) in cmds {
            if init && ctrl_rx.is_closed() {
                return Err(CdpLoopExit::Normal);
            }
            let Some(id) = self.send_cmd(method, params).await else {
                return Err(CdpLoopExit::Disconnected);
            };
            if method == "Page.captureScreenshot" {
                shot_id = id;
            }
        }
        self.pending_shot =
            (shot_id != 0).then(|| PendingShot::new(shot_id, self.motion_seq, self.nav_seq));
        Ok(())
    }

    pub(super) fn reset_view_transition(&mut self, clear_selects: bool, reset_dedup: bool) {
        self.frames.invalidate(self.ctx.generation);
        self.stream_state.reset_for_transition(reset_dedup);
        if clear_selects {
            self.pending_selects.clear();
        }
        self.has_hi_res = false;
        self.last_stream_emit_at = None;
    }

    /// 质量档位变化时重启 screencast；断开返回 `false`。
    pub(super) async fn sync_quality_if_needed(&mut self) -> bool {
        let next_q = self.stream_state.window.target_jpeg_quality();
        if next_q == self.stream_state.applied_quality {
            return true;
        }
        self.stream_state.applied_quality = next_q;
        self.send_cmd("Page.stopScreencast", json!({}))
            .await
            .is_some()
            && self
                .send_cmd(
                    "Page.startScreencast",
                    screencast_params_with_quality(self.vp, next_q),
                )
                .await
                .is_some()
    }

    async fn send_ok(&mut self, method: &str, params: Value) -> Result<u64, CdpLoopExit> {
        self.send_cmd(method, params)
            .await
            .ok_or(CdpLoopExit::Disconnected)
    }

    /// 统一处理全部 8 类控制指令；需要退出循环时返回 `Err(exit)`。
    pub(super) async fn handle_control(
        &mut self,
        ctrl: CdpControl,
        ctrl_rx: &mut mpsc::Receiver<CdpControl>,
        peeked_ctrl: &mut Option<CdpControl>,
    ) -> Result<(), CdpLoopExit> {
        match ctrl {
            CdpControl::FrameAck { frame_id } => {
                self.stream_state.window.on_ack(frame_id, Instant::now());
                if !self.sync_quality_if_needed().await {
                    return Err(CdpLoopExit::Disconnected);
                }
            }
            CdpControl::HandleDialog {
                accept,
                prompt_text,
            } => {
                // 弹窗已关闭或已被响应时丢弃过时指令，防止多 Link 并发误答下一个弹窗。
                if !self.dialog_open || self.dialog_handled {
                    return Ok(());
                }
                self.dialog_handled = true;
                self.send_ok(
                    "Page.handleJavaScriptDialog",
                    handle_js_dialog_params(accept, prompt_text.as_deref()),
                )
                .await?;
            }
            CdpControl::SelectOption {
                selector_id,
                indices,
            } => {
                let expr = build_apply_select_expr(&selector_id, &indices);
                self.send_ok(
                    "Runtime.evaluate",
                    json!({ "expression": expr, "returnByValue": true }),
                )
                .await?;
            }
            CdpControl::SetFileInput {
                backend_node_id,
                paths,
            } => {
                self.send_ok(
                    "DOM.setFileInputFiles",
                    set_file_input_files_params(backend_node_id, &paths),
                )
                .await?;
            }
            CdpControl::Resize(next_vp) => {
                let next_vp = next_vp.clamped();
                if next_vp == self.vp {
                    return Ok(());
                }
                self.vp = next_vp;
                self.reset_view_transition(false, true);
                self.motion_seq = self.motion_seq.saturating_add(1);
                self.refine_deadline = None;
                self.last_front_at = Some(Instant::now());
                self.nav_seq += 1;
                self.stream_state.applied_quality = self.stream_state.window.target_jpeg_quality();
                self.apply_viewport(false, ctrl_rx).await?;
            }
            CdpControl::Input(mut ev) => {
                while let Ok(next) = ctrl_rx.try_recv() {
                    if let CdpControl::Input(input) = &next
                        && merge_input(&mut ev, input)
                    {
                        continue;
                    }
                    *peeked_ctrl = Some(next);
                    break;
                }
                if ctrl_rx.is_closed() {
                    return Err(CdpLoopExit::Normal);
                }
                let now = Instant::now();
                if matches!(ev, WebCdpInputEvent::MouseMove { buttons: 0, .. }) {
                    self.last_hover_at = Some(now);
                } else {
                    self.motion_seq = self.motion_seq.saturating_add(1);
                    self.last_motion_at = Some(now);
                    self.refine_deadline = Some(now + HI_RES_REFINE_DELAY);
                }
                if self
                    .last_front_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= BRING_TO_FRONT_INTERVAL)
                {
                    self.last_front_at = Some(now);
                    self.send_ok("Page.bringToFront", json!({})).await?;
                }
                let probe_xy = self.ctx.interactive.then(|| click_xy(&ev)).flatten();
                for (method, params) in cdp_input_messages(ev) {
                    if ctrl_rx.is_closed() {
                        return Err(CdpLoopExit::Normal);
                    }
                    self.send_ok(method, params).await?;
                }
                if let Some((x, y)) = probe_xy
                    && self.pending_selects.len() < 8
                {
                    let eval_id = self.next_id;
                    let selector_id = format!("mesh-sel-{eval_id}");
                    self.pending_selects
                        .insert(eval_id, SelectProbeEntry { x, y });
                    self.send_ok(
                        "Runtime.evaluate",
                        json!({
                            "expression": build_select_probe_expr(x, y, &selector_id),
                            "returnByValue": true,
                        }),
                    )
                    .await?;
                }
            }
            CdpControl::ExtractSelection { reply } => {
                self.pending_evals.retain(|_, sender| !sender.is_closed());
                if reply.is_closed() {
                    return Ok(());
                }
                if self.pending_evals.len() >= MAX_PENDING_EVALS {
                    let _ = reply.send(Err(WorkspaceError::Io("提取页面文本请求过多".into())));
                    return Ok(());
                }
                let eval_id = self.next_id;
                self.pending_evals.insert(eval_id, reply);
                if self
                    .send_ok(
                        "Runtime.evaluate",
                        json!({ "expression": EXTRACT_SELECTION_EXPR, "returnByValue": true }),
                    )
                    .await
                    .is_err()
                {
                    if let Some(tx) = self.pending_evals.remove(&eval_id) {
                        let _ = tx.send(Err(WorkspaceError::Io("CDP 连接已断开".into())));
                    }
                    return Err(CdpLoopExit::Disconnected);
                }
            }
            CdpControl::Navigate(act) => {
                let now = Instant::now();
                if self.last_frame_at.is_none() {
                    self.first_frame_deadline = now + FIRST_FRAME_STALL_TIMEOUT;
                }
                self.reset_view_transition(true, true);
                self.motion_seq = self.motion_seq.saturating_add(1);
                self.last_motion_at = Some(now);
                self.last_front_at = Some(now);
                self.pending_shot = None;
                self.refine_deadline = Some(now + HI_RES_REFINE_DELAY);
                self.send_ok("Page.bringToFront", json!({})).await?;
                if ctrl_rx.is_closed() {
                    return Err(CdpLoopExit::Normal);
                }
                let (method, params) = match act {
                    WebCdpNavAction::Goto { url } => ("Page.navigate", json!({ "url": url })),
                    WebCdpNavAction::Reload => ("Page.reload", json!({})),
                    WebCdpNavAction::Back | WebCdpNavAction::Forward => {
                        if self.pending_history.len() >= MAX_PENDING_HISTORY {
                            self.pending_history.clear();
                        }
                        let delta = if matches!(act, WebCdpNavAction::Back) {
                            -1
                        } else {
                            1
                        };
                        self.pending_history.insert(self.next_id, delta);
                        ("Page.getNavigationHistory", json!({}))
                    }
                };
                self.send_ok(method, params).await?;
            }
        }
        Ok(())
    }

    pub(super) fn publish_frame(&mut self, now: Instant, payload: FramePayload) -> bool {
        if self.stream_state.dedup.is_duplicate(&payload.data) {
            return false;
        }
        let frame_id = self.stream_state.track_window.then(|| {
            let fid = self.stream_state.next_frame_id;
            self.stream_state.next_frame_id = fid.saturating_add(1);
            self.stream_state.window.on_send(fid, now);
            fid
        });
        let overwritten = self.frames.publish(
            self.ctx.generation,
            EventEnvelope {
                seq: 0,
                ts: Utc::now().timestamp_millis(),
                session_id: Some(self.ctx.session_id.clone()),
                event: Event::WebScreencastFrame {
                    tab_id: self.ctx.tab_id.clone(),
                    target_url: self.cur_url.clone(),
                    title: String::new(),
                    image_base64: payload.data,
                    width: payload.width,
                    height: payload.height,
                    frame_id,
                },
            },
        );
        if let Some(dropped_fid) = overwritten {
            self.stream_state.window.cancel_in_flight(dropped_fid);
        }
        true
    }

    pub(super) fn push_ext_event(&self, ev: Event) {
        // 网页交互事件直接写入本连接私有的 WebFrames 控制队列，彻底杜绝经全局 ephemeral_tx 跨连接串推与 Lagged 丢失。
        self.frames.push_control(
            self.ctx.generation,
            EventEnvelope {
                seq: 0,
                ts: Utc::now().timestamp_millis(),
                session_id: Some(self.ctx.session_id.clone()),
                event: ev,
            },
        );
    }

    pub(super) fn handle_ext_event(&mut self, val: &Value) -> bool {
        if !self.ctx.interactive {
            return false;
        }
        let event = if let Some(id) = val.get("id").and_then(Value::as_u64)
            && let Some(entry) = self.pending_selects.remove(&id)
        {
            parse_select_probe_result(&self.ctx.tab_id, entry.x, entry.y, val)
        } else {
            match (val.get("method").and_then(Value::as_str), val.get("params")) {
                (Some("Page.javascriptDialogOpening"), Some(p)) => {
                    parse_js_dialog_opening(&self.ctx.tab_id, p)
                }
                (Some("Page.fileChooserIntercepted"), Some(p)) => {
                    parse_file_chooser_intercepted(&self.ctx.tab_id, p)
                }
                _ => None,
            }
        };
        if let Some(ev) = event {
            self.push_ext_event(ev);
            return true;
        }
        false
    }

    pub(super) async fn shutdown(mut self) {
        self.pending_evals.clear();
        // 发送清理命令期间保持租约有效，且在 clearDeviceMetricsOverride 前二次核验无新流接管，杜绝 TOCTOU 误清视口。
        let only_holder = |lease: &Option<TargetStreamLease>| {
            lease.as_ref().is_none_or(TargetStreamLease::is_only_holder)
        };
        if only_holder(&self.ctx.target_stream_lease) {
            let _ = self.send_cmd("Page.stopScreencast", json!({})).await;
            if only_holder(&self.ctx.target_stream_lease) {
                let _ = self
                    .send_cmd("Emulation.clearDeviceMetricsOverride", json!({}))
                    .await;
            }
        }
        if let Some(mut lease) = self.ctx.target_stream_lease.take() {
            let _ = lease.release_and_is_last();
        }
    }
}

fn click_xy(ev: &WebCdpInputEvent) -> Option<(i32, i32)> {
    match ev {
        WebCdpInputEvent::MouseDown {
            x,
            y,
            button,
            click_count: 1,
        }
        | WebCdpInputEvent::Click { x, y, button }
            if button.is_empty() || button == "left" =>
        {
            Some((*x, *y))
        }
        _ => None,
    }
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

pub(super) fn parse_screencast_dims(params: &Value, default_w: u32, default_h: u32) -> (u32, u32) {
    const MAX_FRAME_DIM: u32 = 16_384;
    let parse_dim = |ptr: &str, fallback: u32| -> u32 {
        let raw = params.pointer(ptr).and_then(|v| {
            if let Some(n) = v.as_u64() {
                u32::try_from(n).ok()
            } else if let Some(f) = v.as_f64() {
                (f.is_finite() && f >= 1.0 && f <= f64::from(MAX_FRAME_DIM))
                    .then(|| f.round() as u32)
            } else {
                None
            }
        });
        match raw.filter(|&n| n > 0 && n <= MAX_FRAME_DIM) {
            Some(n) => n,
            None => fallback.clamp(1, MAX_FRAME_DIM),
        }
    };
    (
        parse_dim("/metadata/deviceWidth", default_w),
        parse_dim("/metadata/deviceHeight", default_h),
    )
}
