//! Claude 轮内插话：按 `command_lifecycle` 回执跟踪还没被模型看到的插话。
//!
//! CLI 收下插话后回 `queued`，模型看到时回 `started`。本轮 `result` 到达时仍未 `started` 的插话，
//! CLI 会自动接着做一段，这一轮要等那段结束才算完。

use std::collections::HashMap;
use std::sync::{Arc, MutexGuard};
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, TurnUsage};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::claude::conn::ClaudeState;
use crate::claude::control::build_user_frame;
use crate::json_util::str_field;
use crate::session_kit::redacted_error;
use crate::stdio::ndjson::NdjsonChannel;
use crate::traits::{DriverEvent, ProviderError, TurnInput, report_steer};

#[cfg(not(test))]
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(test)]
const RECEIPT_TIMEOUT: Duration = Duration::from_millis(500);
/// 上一段 `result` 之后等 CLI 开始处理插话的上限。
#[cfg(not(test))]
const FOLLOWUP_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(test)]
const FOLLOWUP_TIMEOUT: Duration = Duration::from_millis(500);

/// 因还有插话而暂缓的收尾结论。
#[derive(Clone)]
pub(super) struct HeldResult {
    pub ok: bool,
    pub error: Option<ErrorPayload>,
    pub usage: Option<TurnUsage>,
}

struct PendingSteer {
    /// 等首个回执的一端。
    receipt: Option<oneshot::Sender<()>>,
    delivery_id: Option<String>,
}

#[derive(Default)]
pub(super) struct SteerLedger {
    turn_gen: u64,
    /// 开轮消息的 uuid，CLI 自己开跑的轮次为空。它有回执才说明 CLI 支持插话回执。
    opening: String,
    /// 模型已经看到开轮消息。
    opening_seen: bool,
    supported: bool,
    closed: bool,
    /// 已写给 CLI、模型还没看到的插话。
    pending: HashMap<String, PendingSteer>,
    held: Option<HeldResult>,
    holds: u64,
    /// 前几段的累计用量，异常收尾时不丢。
    usage: Option<TurnUsage>,
}

impl SteerLedger {
    pub(super) fn begin(&mut self, turn_gen: u64, opening: String) {
        *self = Self {
            turn_gen,
            opening,
            holds: self.holds,
            ..Self::default()
        };
    }

    /// CLI 自己开跑的一段当作一轮。没有开轮消息，沿用同一进程上一轮确认过的回执能力。
    pub(super) fn begin_self(&mut self, turn_gen: u64) {
        *self = Self {
            turn_gen,
            supported: self.supported,
            holds: self.holds,
            ..Self::default()
        };
    }

    /// 开轮消息并进还在跑的自启段。
    fn join(&mut self, turn_gen: u64, opening: &str) -> bool {
        let joined = self.turn_gen == turn_gen && self.opening.is_empty() && !self.closed;
        if joined {
            self.opening = opening.to_owned();
        }
        joined
    }

    fn register(
        &mut self,
        turn_gen: u64,
        uuid: String,
        delivery_id: Option<String>,
    ) -> Option<oneshot::Receiver<()>> {
        if self.turn_gen != turn_gen || !self.supported || self.closed {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        let receipt = Some(tx);
        self.pending.insert(
            uuid,
            PendingSteer {
                receipt,
                delivery_id,
            },
        );
        Some(rx)
    }

    /// CLI 撤掉了最后一条插话时，交还暂缓的结论。
    fn lifecycle(
        &mut self,
        uuid: &str,
        state: &str,
        events: &mpsc::UnboundedSender<DriverEvent>,
    ) -> Option<HeldResult> {
        if uuid == self.opening {
            self.supported = true;
            if matches!(state, "started" | "completed") {
                self.opening_seen = true;
                self.held = None;
            }
            return None;
        }
        let steer = self.pending.get_mut(uuid)?;
        let seen = matches!(state, "started" | "completed");
        // 被 CLI 撤掉的不再上报，保持“还没看到”。
        if seen || state == "queued" {
            report_steer(events, steer.delivery_id.as_ref(), !seen);
        }
        if let Some(tx) = steer.receipt.take()
            && (seen || state == "queued")
        {
            let _ = tx.send(());
        }
        if state == "queued" {
            return None;
        }
        self.pending.remove(uuid);
        if seen {
            self.held = None;
        } else if self.pending.is_empty() {
            return self.held.take();
        }
        None
    }

    /// `result` 到达：还有插话，或这是开轮消息之前那段自启的结果，就暂缓收尾并返回本次暂缓编号；
    /// 否则从此不再接收插话。
    pub(super) fn hold(
        &mut self,
        turn_gen: u64,
        result: &HeldResult,
        self_started: bool,
    ) -> Option<u64> {
        let before_opening = self_started && !self.opening.is_empty() && !self.opening_seen;
        if self.turn_gen != turn_gen || (self.pending.is_empty() && !before_opening) {
            self.closed = true;
            return None;
        }
        self.usage.clone_from(&result.usage);
        self.held = Some(result.clone());
        self.holds += 1;
        Some(self.holds)
    }

    pub(super) fn expire(&mut self, hold: u64) -> Option<HeldResult> {
        (self.holds == hold).then(|| self.held.take()).flatten()
    }

    /// 新的一段已经开跑，收尾结论以它的 `result` 为准。
    pub(super) fn segment_started(&mut self) {
        self.held = None;
    }

    /// 停止接收插话，返回是否还有模型没看到的插话。
    pub(super) fn seal(&mut self) -> bool {
        self.closed = true;
        !self.pending.is_empty()
    }

    /// 轮次收尾：放掉等回执的调用方，交出前几段的用量。
    pub(super) fn close(&mut self, turn_gen: u64) -> Option<TurnUsage> {
        if self.turn_gen != turn_gen {
            return None;
        }
        self.closed = true;
        self.pending.clear();
        self.held = None;
        self.usage.take()
    }
}

impl ClaudeState {
    /// 开轮时 CLI 正在自己跑一段：把输入写进去，由它接着处理。返回假表示那段已在收尾。
    pub(super) async fn join_self_turn(&self, turn_gen: u64, input: &TurnInput) -> bool {
        let opening = Uuid::new_v4().to_string();
        {
            let _sent = self.sent_turn.lock().await;
            if !self.flags.running(turn_gen) || !self.steer_ledger().join(turn_gen, &opening) {
                return false;
            }
            let _ = self.events.send(DriverEvent::SelfTurnJoined);
        }
        let mut frame = build_user_frame(input);
        frame["uuid"] = opening.into();
        let sent = match self.channel.get_alive_for_turn(&self.flags, turn_gen).await {
            Some(channel) => channel.send(&frame).await,
            None => Err(ProviderError::Process("Claude 连接在发送前已断开".into())),
        };
        match sent {
            Ok(()) => input.accepted(&self.events),
            Err(err) => {
                let error =
                    redacted_error(ErrorCode::AgentExited, &err.to_string(), &self.mcp_servers);
                self.finish_turn(turn_gen, false, false, Some(error), None)
                    .await;
            }
        }
        true
    }

    pub(super) fn steer_ledger(&self) -> MutexGuard<'_, SteerLedger> {
        self.steers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 只有 `Unsupported` 代表确定没投递，上层据此排队；回执超时属于结果不明。
    pub(super) async fn steer_turn(&self, input: &TurnInput) -> Result<(), ProviderError> {
        let unsupported = |why: &str| ProviderError::Unsupported(why.into());
        // 持锁到写完：打断帧必须排在插话之后，CLI 才能一并撤掉它。
        let gate = self.steer_gate.lock().await;
        if !self.approvals.is_empty().await || !self.questions.is_empty().await {
            return Err(unsupported("当前轮次正在等待审批或提问回答"));
        }
        let Some(turn_gen) = self.flags.current().filter(|g| self.flags.running(*g)) else {
            return Err(unsupported("当前没有进行中的轮次可供插话"));
        };
        let Some(channel) = self.channel.get_alive_for_turn(&self.flags, turn_gen).await else {
            return Err(unsupported("当前轮次尚未连上 Claude"));
        };
        let uuid = Uuid::new_v4().to_string();
        let Some(receipt) =
            self.steer_ledger()
                .register(turn_gen, uuid.clone(), input.delivery_id.clone())
        else {
            return Err(unsupported("当前轮次不接收插话"));
        };
        let mut frame = build_user_frame(input);
        frame["uuid"] = uuid.clone().into();
        if channel.send(&frame).await.is_err() {
            self.steer_ledger().pending.remove(&uuid);
            return Err(unsupported("插话没能写给 Claude"));
        }
        drop(gate);
        match tokio::time::timeout(RECEIPT_TIMEOUT, receipt).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(unsupported("当前轮次已结束")),
            Err(_) => Err(ProviderError::Process(
                "Claude 插话回执超时，未自动重发".into(),
            )),
        }
    }

    pub(super) async fn on_command_lifecycle(&self, conn_gen: u64, msg: &Value) {
        let (Some(uuid), Some(state), Some(turn_gen)) = (
            str_field(msg, "command_uuid"),
            str_field(msg, "state"),
            self.flags.current_for_conn(conn_gen),
        ) else {
            return;
        };
        let dropped = self.steer_ledger().lifecycle(uuid, state, &self.events);
        if let Some(held) = dropped {
            self.finish_held(turn_gen, held).await;
        }
    }

    /// CLI 迟迟不开始处理插话时结束进程并报错，避免轮次挂住或插话事后自己跑起来。
    pub(super) fn watch_followup(
        self: &Arc<Self>,
        channel: &Arc<NdjsonChannel>,
        turn_gen: u64,
        hold: u64,
    ) {
        let state = Arc::clone(self);
        let channel = Arc::clone(channel);
        tokio::spawn(async move {
            tokio::time::sleep(FOLLOWUP_TIMEOUT).await;
            let Some(held) = state.steer_ledger().expire(hold) else {
                return;
            };
            if state.flags.current() != Some(turn_gen) {
                return;
            }
            state.detach_channel_and_reset_applied(&channel).await;
            let error = held.error.unwrap_or_else(|| {
                redacted_error(
                    ErrorCode::TurnFailed,
                    "Claude 没有处理这条消息，请重新发送",
                    &state.mcp_servers,
                )
            });
            state
                .finish_turn(turn_gen, false, false, Some(error), None)
                .await;
        });
    }

    async fn finish_held(&self, turn_gen: u64, held: HeldResult) {
        self.finish_turn(turn_gen, held.ok, false, held.error, held.usage)
            .await;
    }
}
