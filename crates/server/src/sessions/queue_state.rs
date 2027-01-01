//! 用户排队与系统唤醒队列状态机：搁置/提升闸门、出队决策、系统唤醒合并与队列广播。

use std::collections::VecDeque;

use mesh_protocol::{Event, ImageAttachment, ProviderKind, QueuedMessage, SessionStatus};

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
/// 单会话排队用户消息最大条数（与 `MAX_SYSTEM_QUEUE` 对齐，防止大量仅图/空壳消息堆放大）。
pub(in crate::sessions) const MAX_QUEUE_LEN: usize = 32;
/// 单会话排队图片 Base64 总字节硬上限（48 MiB，最多容纳约 2 条满额多图消息，防止内存无界增长）。
pub(in crate::sessions) const MAX_QUEUE_IMAGES_BASE64_BYTES: usize = 48 * 1024 * 1024;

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

/// 统计队列中所有待发消息的图片 Base64 总字节数。
pub(in crate::sessions) fn queue_image_bytes(queue: &VecDeque<QueuedMessage>) -> usize {
    queue
        .iter()
        .flat_map(|m| m.images.iter())
        .map(|img| img.data_base64.len())
        .sum()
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

/// 统一校验 Agy 会话在存在待答 `deferred` 异步提问期间禁止发送/出队图片附件。
pub(in crate::sessions) fn check_agy_deferred_images(
    state: &LiveState,
    images: &[ImageAttachment],
) -> Result<(), SessionError> {
    if !images.is_empty()
        && state.session.provider == ProviderKind::Agy
        && state.pending_questions.iter().any(|q| q.deferred)
    {
        return Err(SessionError::InvalidInput(
            "当前正在回答 Agy 的提问，仅支持纯文字回复，请移除图片后发送或直接点击上方选项卡片"
                .into(),
        ));
    }
    Ok(())
}

/// 统一校验入队条数、文本总字节与排队图片 Base64 总字节上限。
pub(in crate::sessions) fn check_queue_enqueue_budget(
    queue: &VecDeque<QueuedMessage>,
    incoming_text_bytes: usize,
    incoming_image_bytes: usize,
) -> Result<(), SessionError> {
    if queue.len() >= MAX_QUEUE_LEN {
        return Err(SessionError::InvalidInput(format!(
            "排队消息条数已达上限 {MAX_QUEUE_LEN}，请等待处理或取消部分排队消息"
        )));
    }
    check_queue_text_budget(queue, 0, incoming_text_bytes)?;
    let next_images = queue_image_bytes(queue).saturating_add(incoming_image_bytes);
    if next_images > MAX_QUEUE_IMAGES_BASE64_BYTES {
        return Err(SessionError::InvalidInput(
            "排队图片总大小超出上限，请等待处理或取消部分排队消息".into(),
        ));
    }
    Ok(())
}

/// 零堆分配严格校验标准 RFC-4648 Base64（无空白、合法填充、非空解码、末位填充比特归零）。
pub(in crate::sessions) fn validate_base64_non_empty(raw: &str) -> Result<(), SessionError> {
    let invalid = || SessionError::InvalidInput("图片 Base64 数据无效".into());
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return Err(SessionError::InvalidInput("图片数据不能为空".into()));
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(invalid());
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let len = bytes.len();
    for &b in &bytes[..len - 2] {
        if val(b).is_none() {
            return Err(invalid());
        }
    }
    match (bytes[len - 2], bytes[len - 1]) {
        (b'=', b'=') => {
            let Some(v) = val(bytes[len - 3]) else {
                return Err(invalid());
            };
            if v & 0x0f != 0 {
                return Err(invalid());
            }
        }
        (b'=', _) => return Err(invalid()),
        (p, b'=') => {
            let Some(v) = val(p) else {
                return Err(invalid());
            };
            if v & 0x03 != 0 {
                return Err(invalid());
            }
        }
        (a, b) => {
            if val(a).is_none() || val(b).is_none() {
                return Err(invalid());
            }
        }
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
        if let Some(msg) = self.queue.front().cloned() {
            let resume = self.gate == QueueGate::Promoting && self.session.parent_id.is_none();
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
            Next::User { .. } => {}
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
    /// 只读构建 `QueueUpdated` 载荷并先落盘 SQLite，成功后依次提交内存变更、再广播 `QueueUpdated`；
    /// 写库失败时内存队列、`QueueGate` 与打断标志零污染（不克隆图片 Base64），广播时内存已同步。
    pub(in crate::sessions) async fn commit_queue_edit<P, R>(
        &self,
        engine: &Engine,
        build: impl FnOnce(&LiveState) -> Result<(Vec<QueuedMessage>, bool, P), SessionError>,
        apply: impl FnOnce(&mut LiveState, P) -> R,
    ) -> Result<R, SessionError> {
        self.commit_queue_edit_with_resume(engine, false, None, build, apply)
            .await
    }

    /// 同 `commit_queue_edit`；`clear_auto_continue_paused` 为真时在单事务内同时解除协作暂停标记，
    /// 避免入队失败却提前解除暂停。
    pub(in crate::sessions) async fn commit_queue_edit_with_resume<P, R>(
        &self,
        engine: &Engine,
        clear_auto_continue_paused: bool,
        incoming: Option<(&QueuedMessage, Option<&str>)>,
        build: impl FnOnce(&LiveState) -> Result<(Vec<QueuedMessage>, bool, P), SessionError>,
        apply: impl FnOnce(&mut LiveState, P) -> R,
    ) -> Result<R, SessionError> {
        let mut gate = self.persist_gate.lock().await;
        let (session, mut events, plan) = {
            let state = self.inner.lock().await;
            let (queue, held, plan) = build(&state)?;
            let mut session = state.session.clone();
            let mut occupied = state.in_flight_deferred_answers.clone();
            let mut events = Vec::new();
            occupied.retain(|qid, owner| {
                let keep =
                    state.turn_id() == Some(owner.as_str()) || queue.iter().any(|m| &m.id == owner);
                if !keep {
                    events.push(Event::AnswerPending {
                        question_id: qid.clone(),
                        pending: false,
                    });
                }
                keep
            });
            if let Some((msg, Some(qid))) = incoming {
                occupied.insert(qid.to_owned(), msg.id.clone());
                events.push(Event::AnswerPending {
                    question_id: qid.to_owned(),
                    pending: true,
                });
            }
            if !events.is_empty() {
                session.pending_summary = crate::sessions::pump::compute_visible_pending_summary(
                    &state.pending,
                    &state.pending_questions,
                    &occupied,
                );
                session.updated_at = crate::util::now_ms();
            }
            events.push(Event::QueueUpdated { queue, held });
            (session, events, plan)
        };
        if events.len() > 1 {
            events.push(Event::SessionUpdated {
                session: Box::new(engine.enrich(session.clone()).await),
            });
        }
        let _guard = engine.publish_lock.lock().await;
        let saved = engine
            .store
            .save_with_pending(&session, events, clear_auto_continue_paused, incoming)
            .await
            .map_err(engine::map_store)?;
        let out = {
            let mut state = self.inner.lock().await;
            let out = apply(&mut state, plan);
            state.session.pending_summary = session.pending_summary;
            state.session.updated_at = session.updated_at;
            *gate = state.advance_rev();
            out
        };
        for envelope in saved {
            let _ = engine.events.send(envelope);
        }
        Ok(out)
    }

    /// 仅落盘并广播当前内存队列快照（无状态修改）。
    pub(in crate::sessions) async fn publish_queue_snapshot(
        &self,
        engine: &Engine,
    ) -> Result<(), SessionError> {
        let (session_id, queue, held) = {
            let state = self.inner.lock().await;
            (
                state.session.id.clone(),
                queue_snapshot(&state.queue),
                state.is_queue_held(),
            )
        };
        engine::publish(
            engine,
            Some(&session_id),
            Event::QueueUpdated { queue, held },
        )
        .await?;
        Ok(())
    }

    /// 广播当前队列状态（仅记录失败告警，不阻断主状态机推进）。
    pub(in crate::sessions) async fn broadcast_queue_state(&self, engine: &Engine, ctx: &str) {
        if let Err(err) = self.publish_queue_snapshot(engine).await {
            tracing::warn!(session_id = %self.id, "{ctx}广播队列状态失败: {err}");
        }
    }
}

/// 生成仅含图片元数据的排队消息预览（剥离 Base64 大载荷）。
pub(in crate::sessions) fn queued_meta(msg: &QueuedMessage) -> QueuedMessage {
    QueuedMessage {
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
    }
}

/// 队列广播与详情都只需要图片元数据；不克隆大图，原始数据留给出队或撤回。
pub(in crate::sessions) fn queue_snapshot(queue: &VecDeque<QueuedMessage>) -> Vec<QueuedMessage> {
    queue.iter().map(queued_meta).collect()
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
#[path = "queue_state_tests.rs"]
mod tests;
