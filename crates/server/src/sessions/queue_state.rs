//! 用户排队与系统唤醒队列状态机：搁置/提升闸门、出队决策、系统唤醒合并与队列广播。

use std::collections::VecDeque;

use mesh_protocol::{Event, ImageAttachment, QueuedMessage, SessionStatus};

use crate::sessions::SessionError;
use crate::sessions::engine::{self, Engine};
use crate::sessions::live::{LiveSession, LiveState};

/// 单批合并的系统唤醒字符上限；积压超长时自动分批，不截断已入队消息（入队总条数受 `MAX_SYSTEM_QUEUE` 保护）。
const MAX_WAKE_BATCH_CHARS: usize = 12_000;
const WAKE_SEPARATOR: &str = "\n\n";
/// 单条消息正文最大字节数（2 MiB，防止超大文本击穿单帧预算）。
pub(in crate::sessions) const MAX_MESSAGE_TEXT_BYTES: usize = 2 * 1024 * 1024;
/// 单会话排队消息文本总字节上限（4 MiB，防止 `GetSession` / `QueueUpdated` 锁死）。
pub(in crate::sessions) const MAX_QUEUE_TOTAL_BYTES: usize = 4 * 1024 * 1024;

/// 校验单条用户消息/拒绝理由/提问回答正文字节数不超过上限。
pub(in crate::sessions) fn check_message_text_bytes(text: &str) -> Result<(), SessionError> {
    if text.len() > MAX_MESSAGE_TEXT_BYTES {
        return Err(SessionError::InvalidInput("消息正文超出长度上限".into()));
    }
    Ok(())
}

/// 统计队列中所有待发消息的正文总字节数。
pub(in crate::sessions) fn queue_text_bytes(queue: &VecDeque<QueuedMessage>) -> usize {
    queue.iter().map(|m| m.text.len()).sum()
}

/// 校验新增或替换文本后队列总字节数不超出 `MAX_QUEUE_TOTAL_BYTES`。
pub(in crate::sessions) fn check_queue_text_budget(
    queue: &VecDeque<QueuedMessage>,
    replaced_bytes: usize,
    incoming_bytes: usize,
) -> Result<(), SessionError> {
    let total = queue_text_bytes(queue)
        .saturating_sub(replaced_bytes)
        .saturating_add(incoming_bytes);
    if total > MAX_QUEUE_TOTAL_BYTES {
        return Err(SessionError::InvalidInput(
            "排队消息总量超出上限，请等待处理或取消部分排队消息".into(),
        ));
    }
    Ok(())
}

/// 会话排队闸门（统一约束用户队列与系统唤醒队列），取代互相牵制的双轨状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::sessions) enum QueueGate {
    /// 当前轮次收尾后按 FIFO 自动续跑（先用户队列，后系统唤醒）。
    Open,
    /// 手动打断、异常退出或续跑启动失败后搁置，直到用户后续发新消息、提升或清空。
    Held,
    /// 队首用户消息已被提升为下一轮：收尾后优先启动，期间拒绝插话。
    Promoting,
}

/// 轮次收尾后下一步要启动的工作。
pub(in crate::sessions) enum Next {
    User { msg: QueuedMessage, resume: bool },
    System(String),
    Idle,
}

impl LiveState {
    /// 按 ID 取出用户排队消息；已被提升的队首消息不可再撤回。
    pub(in crate::sessions) fn take_queued(
        &mut self,
        queue_id: &str,
    ) -> Result<QueuedMessage, SessionError> {
        let not_found = || SessionError::NotFound(queue_id.to_owned());
        let pos = self
            .queue
            .iter()
            .position(|item| item.id == queue_id)
            .ok_or_else(not_found)?;
        if self.gate == QueueGate::Promoting && pos == 0 {
            return Err(not_found());
        }
        self.queue.remove(pos).ok_or_else(not_found)
    }

    /// 决定收尾后的下一项：搁置态一律停步；否则用户队列优先，其次把积压的系统唤醒合并为一轮。
    pub(in crate::sessions) fn take_next(&mut self) -> Next {
        if self.gate == QueueGate::Held {
            return Next::Idle;
        }
        if let Some(msg) = self.queue.pop_front() {
            let resume = self.gate == QueueGate::Promoting && self.session.parent_id.is_none();
            self.gate = QueueGate::Open;
            return Next::User { msg, resume };
        }
        if self.gate == QueueGate::Promoting {
            self.gate = QueueGate::Open;
        }
        // 与 `has_pending_work()` 契约保持一致：Error 态不再自动消费 system_queue。
        if self.session.status == SessionStatus::Error {
            return Next::Idle;
        }
        match drain_wake_batch(&mut self.system_queue) {
            Some(text) => Next::System(text),
            None => Next::Idle,
        }
    }

    /// 当用户队列或系统唤醒队列非空时将闸门置为 `Held`，返回是否需要对外广播用户队列暂停态。
    pub(in crate::sessions) fn hold_if_nonempty(&mut self) -> bool {
        let changed = self.gate != QueueGate::Held
            && (!self.queue.is_empty() || !self.system_queue.is_empty());
        if changed {
            self.gate = QueueGate::Held;
        }
        changed && !self.queue.is_empty()
    }

    /// 用户新入队或显式恢复时打开搁置闸门，并在打断收尾期内标记已恢复以防收尾回手搁置。
    pub(in crate::sessions) fn open_gate_for_resume(&mut self) {
        if self.gate == QueueGate::Held {
            self.gate = QueueGate::Open;
        }
        if let Some(turn) = self.current_turn.as_mut()
            && turn.interrupting
        {
            turn.queue_resumed_during_interrupt = true;
        }
    }

    /// 用户队列当前是否对外表现为暂停搁置态。
    pub(in crate::sessions) fn is_queue_held(&self) -> bool {
        self.gate == QueueGate::Held && !self.queue.is_empty()
    }

    /// 启动尚未入库即失败时原样放回队首（系统唤醒的合并文本整体放回，保持顺序）。
    pub(in crate::sessions) fn restore(&mut self, next: Next) {
        match next {
            Next::User { msg, .. } => self.queue.push_front(msg),
            Next::System(text) => self.system_queue.push_front(text),
            Next::Idle => {}
        }
    }

    /// 是否仍有会自动触发新一轮的排队工作（决定驱动能否休眠、会话能否驱逐）。
    /// 搁置态及续跑失败后的 Error 态均不再自动续跑，驱动必须可回收。
    pub(in crate::sessions) fn has_pending_work(&self) -> bool {
        if self.gate == QueueGate::Held {
            return false;
        }
        !self.queue.is_empty()
            || (!self.system_queue.is_empty() && self.session.status != SessionStatus::Error)
    }
}

impl LiveSession {
    /// 在 `inner` 锁内修改队列相关状态，随后统一广播最新队列快照；修改失败则不广播。
    pub(in crate::sessions) async fn edit_queue<R>(
        &self,
        engine: &Engine,
        edit: impl FnOnce(&mut LiveState) -> Result<R, SessionError>,
    ) -> Result<R, SessionError> {
        let (session_id, queue, held, out) = {
            let mut state = self.inner.lock().await;
            let out = edit(&mut state)?;
            let held = state.is_queue_held();
            (
                state.session.id.clone(),
                queue_snapshot(&state.queue),
                held,
                out,
            )
        };
        engine::publish(
            engine,
            Some(&session_id),
            Event::QueueUpdated { queue, held },
        )
        .await?;
        Ok(out)
    }

    /// 广播当前队列状态（仅记录失败告警，不阻断主状态机推进）。
    pub(in crate::sessions) async fn broadcast_queue_state(&self, engine: &Engine, ctx: &str) {
        if let Err(err) = self.edit_queue(engine, |_| Ok(())).await {
            tracing::warn!(session_id = %self.id, "{ctx}广播队列状态失败: {err}");
        }
    }
}

/// 队列广播与详情都只需要图片元数据；不克隆大图，原始数据留给出队或撤回。
pub(in crate::sessions) fn queue_snapshot(queue: &VecDeque<QueuedMessage>) -> Vec<QueuedMessage> {
    queue
        .iter()
        .map(|msg| QueuedMessage {
            id: msg.id.clone(),
            text: msg.text.clone(),
            queued_at: msg.queued_at,
            images: msg
                .images
                .iter()
                .map(|image| ImageAttachment {
                    name: image.name.clone(),
                    mime_type: image.mime_type.clone(),
                    data_base64: String::new(),
                })
                .collect(),
        })
        .collect()
}

/// 从队首起按字符上限合并系统唤醒；首条无论多长都单独成批。
fn drain_wake_batch(queue: &mut VecDeque<String>) -> Option<String> {
    let mut batch = queue.pop_front()?;
    let mut chars = batch.chars().count();
    while let Some(next) = queue.front() {
        let cost = WAKE_SEPARATOR.len() + next.chars().count();
        if chars + cost > MAX_WAKE_BATCH_CHARS {
            break;
        }
        chars += cost;
        let Some(next) = queue.pop_front() else {
            break;
        };
        batch.push_str(WAKE_SEPARATOR);
        batch.push_str(&next);
    }
    Some(batch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued(items: &[&str]) -> VecDeque<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn wake_backlog_merges_into_one_turn_in_order() {
        let mut queue = queued(&["任务 A 完成", "任务 B 完成", "任务 C 失败"]);
        let merged = drain_wake_batch(&mut queue);
        assert_eq!(
            merged.as_deref(),
            Some("任务 A 完成\n\n任务 B 完成\n\n任务 C 失败")
        );
        assert!(queue.is_empty());
        assert!(drain_wake_batch(&mut queue).is_none());
    }

    #[test]
    fn oversized_backlog_splits_into_batches_without_dropping_the_oldest() {
        let big = "甲".repeat(MAX_WAKE_BATCH_CHARS - 3);
        let mut queue = queued(&[&big, "紧随其后", "第三条"]);
        // 首批只含最旧一条（再并入任何一条都会超限），其余顺序保留给下一批。
        assert!(drain_wake_batch(&mut queue).is_some_and(|first| first == big));
        assert_eq!(
            drain_wake_batch(&mut queue).as_deref(),
            Some("紧随其后\n\n第三条")
        );

        // 单条自身超限也必须完整成批，不截断不丢失。
        let huge = "乙".repeat(MAX_WAKE_BATCH_CHARS + 5);
        let mut queue = queued(&[&huge, "后续"]);
        assert!(drain_wake_batch(&mut queue).is_some_and(|first| first == huge));
        assert_eq!(drain_wake_batch(&mut queue).as_deref(), Some("后续"));
    }
}
