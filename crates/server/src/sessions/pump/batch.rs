//! 流式文本/思考增量短窗口聚合缓冲与回滚吸收逻辑。

use std::time::Duration;

use mesh_protocol::{Event, StreamChannel};
use mesh_providers::DriverEvent;
use tokio::time::Instant;

/// 流式文字/思考增量合并窗口（~22 Hz），在丝滑流式感与低 SQLite 写放大之间取得平衡。
const DELTA_FLUSH_WINDOW: Duration = Duration::from_millis(45);
/// 单批增量达到上限立即落盘，避免大块输出积压。
pub(super) const DELTA_FLUSH_BYTES: usize = 2048;

#[derive(Default)]
pub(super) struct DeltaBatch {
    pub(super) kind: Option<StreamChannel>,
    pub(super) buf: String,
    pub(super) deadline: Option<Instant>,
}

impl DeltaBatch {
    fn shrink_if_oversized(&mut self) {
        if self.buf.capacity() > DELTA_FLUSH_BYTES * 4 {
            self.buf.shrink_to(DELTA_FLUSH_BYTES);
        }
    }

    pub(super) fn take_event(&mut self) -> Option<Event> {
        let kind = self.kind.take()?;
        self.deadline = None;
        if self.buf.is_empty() {
            return None;
        }
        // 复制出精确长度的增量并清空复用缓冲容量，避免每个 45ms 窗口从 0 重新指数扩容；突发超大块后回缩。
        let text = self.buf.clone();
        self.buf.clear();
        self.shrink_if_oversized();
        Some(match kind {
            StreamChannel::Text => Event::TextDelta { text },
            StreamChannel::Thinking => Event::ThinkingDelta { text },
        })
    }

    pub(super) fn push(&mut self, kind: StreamChannel, text: &str) {
        if self.kind.is_none() {
            self.kind = Some(kind);
            self.deadline = Some(Instant::now() + DELTA_FLUSH_WINDOW);
        }
        self.buf.push_str(text);
    }

    /// 优先从尚未落盘的同通道内存缓冲末尾抵消回滚字数，返回仍需发事件撤回的剩余字数。
    pub(super) fn rollback(&mut self, channel: StreamChannel, chars: usize) -> usize {
        if chars == 0 || self.kind != Some(channel) || self.buf.is_empty() {
            return chars;
        }
        let trimmed = trim_trailing_chars(&mut self.buf, chars);
        if self.buf.is_empty() {
            self.kind = None;
            self.deadline = None;
            self.shrink_if_oversized();
        }
        chars.saturating_sub(trimmed)
    }
}

pub(super) fn as_delta(event: &DriverEvent) -> Option<(StreamChannel, &str)> {
    match event {
        DriverEvent::TextDelta { text } => Some((StreamChannel::Text, text.as_str())),
        DriverEvent::ThinkingDelta { text } => Some((StreamChannel::Thinking, text.as_str())),
        _ => None,
    }
}

pub(super) async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn trim_trailing_chars(buf: &mut String, count: usize) -> usize {
    let mut trimmed = 0;
    let mut cut = buf.len();
    for (idx, _) in buf.char_indices().rev() {
        if trimmed == count {
            break;
        }
        cut = idx;
        trimmed += 1;
    }
    buf.truncate(cut);
    trimmed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_batch_rollback_absorbs_buffered_chars_and_preserves_other_channel() {
        let mut batch = DeltaBatch::default();
        batch.push(StreamChannel::Text, "前置草稿⭐🚀");
        // 回滚 3 个字符（`稿⭐🚀`）完全在内存缓冲内吸收，无需下发事件。
        assert_eq!(batch.rollback(StreamChannel::Text, 3), 0);
        assert_eq!(batch.buf, "前置草");
        // 另一通道回滚不会误伤当前通道缓冲，原样透传剩余字数。
        assert_eq!(batch.rollback(StreamChannel::Thinking, 5), 5);
        assert_eq!(batch.buf, "前置草");
        // 回滚量大于当前缓冲时清空缓冲，仅返回需向已落盘历史回滚的差额。
        assert_eq!(batch.rollback(StreamChannel::Text, 10), 7);
        assert!(batch.buf.is_empty());
        assert!(batch.kind.is_none());
        assert!(batch.deadline.is_none());
    }

    #[test]
    fn delta_batch_take_event_reuses_capacity_and_shrinks_after_burst() {
        let mut batch = DeltaBatch::default();
        batch.push(StreamChannel::Text, "第一批流式内容");
        let cap_before = batch.buf.capacity();
        assert!(matches!(
            batch.take_event(),
            Some(Event::TextDelta { text }) if text == "第一批流式内容"
        ));
        assert!(batch.buf.is_empty());
        assert!(batch.buf.capacity() >= cap_before);

        batch.push(StreamChannel::Text, &"x".repeat(DELTA_FLUSH_BYTES * 6));
        assert!(batch.take_event().is_some());
        assert!(batch.buf.capacity() <= DELTA_FLUSH_BYTES * 4);

        let burst = "y".repeat(DELTA_FLUSH_BYTES * 6);
        batch.push(StreamChannel::Text, &burst);
        assert_eq!(batch.rollback(StreamChannel::Text, burst.len()), 0);
        assert!(batch.buf.is_empty());
        assert!(batch.buf.capacity() <= DELTA_FLUSH_BYTES * 4);
    }
}
