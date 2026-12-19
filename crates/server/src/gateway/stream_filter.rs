//! 连接级重连补齐预算：限制单次 `since_seq` / 滞后补齐的事件条数与序列化字节数，
//! 超限后由补齐页发送显式 `ServerFrame::StreamResync { latest_seq }` 通知客户端重拉权威快照。

use std::io;

use mesh_protocol::EventEnvelope;

/// 单次断线补齐允许逐条回放的最大事件数，超出后发送显式 `StreamResync`。
pub(in crate::gateway) const CATCHUP_MAX_EVENTS: usize = 256;
/// 单次断线补齐允许逐条回放的最大序列化字节数（1 MiB），防止弱网/中继通道被历史正文淹没。
pub(in crate::gateway) const CATCHUP_MAX_BYTES: usize = 1024 * 1024;

/// 统计单条事件信封 JSON 序列化字节数（零堆分配）。
pub(in crate::gateway) fn estimate_envelope_bytes(envelope: &EventEnvelope) -> usize {
    struct ByteCounter(usize);
    impl io::Write for ByteCounter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, envelope);
    counter.0
}

/// 单次补齐过程的条数与体积预算追踪器。
#[derive(Debug, Clone)]
pub(in crate::gateway) struct CatchupBudget {
    sent_events: usize,
    sent_bytes: usize,
    max_events: usize,
    max_bytes: usize,
}

impl Default for CatchupBudget {
    fn default() -> Self {
        Self::new(CATCHUP_MAX_EVENTS, CATCHUP_MAX_BYTES)
    }
}

impl CatchupBudget {
    pub(in crate::gateway) fn new(max_events: usize, max_bytes: usize) -> Self {
        Self {
            sent_events: 0,
            sent_bytes: 0,
            max_events,
            max_bytes,
        }
    }

    /// 尝试计入一条即将发送的补齐事件；若超条数或体积上限则返回 `false`（触发显式 `StreamResync`）。
    pub(in crate::gateway) fn try_consume(&mut self, envelope: &EventEnvelope) -> bool {
        let next_events = self.sent_events.saturating_add(1);
        if next_events > self.max_events {
            return false;
        }
        let bytes = estimate_envelope_bytes(envelope);
        let next_bytes = self.sent_bytes.saturating_add(bytes);
        if next_bytes > self.max_bytes {
            return false;
        }
        self.sent_events = next_events;
        self.sent_bytes = next_bytes;
        true
    }
}

#[cfg(test)]
#[path = "stream_filter_tests.rs"]
mod tests;
