//! 服务端出站帧序列化预算控制与超限分页（绝不静默丢弃事件并推进游标）。

use mesh_protocol::{ErrorCode, ErrorPayload, Reply, RpcResult, ServerFrame};
use mesh_transport::Channel;

// 与传输层 32 MiB 明文上限之间留出余量，序列化过程中即限制缓冲区增长。
pub(super) const FRAME_BUDGET: usize = 32 * 1024 * 1024 - 64 * 1024;
const INITIAL_FRAME_BUF_CAPACITY: usize = 4096;
struct FrameBuffer {
    bytes: Option<Vec<u8>>,
    len: usize,
    budget: usize,
}

impl std::io::Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.budget - self.len {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.len += bytes.len();
        if let Some(buf) = &mut self.bytes {
            buf.extend_from_slice(bytes);
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 按原始编码长度保留连续的一页。普通历史从尾部取，协作回放从头部取。
fn shorten_page(frame: &mut ServerFrame, budget: usize) -> bool {
    let mut size = crate::util::json_serialized_len(frame);
    let ServerFrame::Response {
        result: RpcResult::Ok(reply),
        ..
    } = frame
    else {
        return false;
    };
    let (events, more, forward) = match reply.as_mut() {
        Reply::SessionDetail {
            events, has_more, ..
        }
        | Reply::SessionHistoryPage { events, has_more } => (events, has_more, false),
        Reply::CollabTurnEvents { events, has_more } => (events, has_more, true),
        _ => return false,
    };
    let mut cut = 0;
    while size > budget && cut < events.len() {
        let idx = if forward { events.len() - 1 - cut } else { cut };
        size = size.saturating_sub(1 + crate::util::json_serialized_len(&events[idx]));
        cut += 1;
    }
    if cut == 0 || cut == events.len() {
        return false;
    }
    if forward {
        events.truncate(events.len() - cut);
    } else {
        events.drain(..cut);
    }
    *more = true;
    true
}

fn replace_with_oversized_error(result: &mut RpcResult) {
    *result = RpcResult::Err(ErrorPayload::new(
        ErrorCode::Workspace,
        "响应内容超过单帧传输上限",
    ));
}

pub(super) fn fit_frame(
    mut frame: ServerFrame,
    budget: usize,
    keep_bytes: bool,
) -> serde_json::Result<Option<Vec<u8>>> {
    let mut buf = FrameBuffer {
        bytes: keep_bytes.then(|| Vec::with_capacity(INITIAL_FRAME_BUF_CAPACITY.min(budget))),
        len: 0,
        budget,
    };
    let mut replaced = false;
    loop {
        match serde_json::to_writer(&mut buf, &frame) {
            Ok(()) => return Ok(Some(buf.bytes.unwrap_or_default())),
            Err(err) if err.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
                if replaced {
                    return Ok(None);
                }
                if !shorten_page(&mut frame, budget) {
                    match &mut frame {
                        ServerFrame::Event { envelope } if envelope.seq > 0 => {
                            frame = ServerFrame::StreamResync {
                                latest_seq: envelope.seq,
                            };
                        }
                        ServerFrame::Event { .. } | ServerFrame::StreamResync { .. } => {
                            return Ok(None);
                        }
                        ServerFrame::Response { result, .. } => {
                            replace_with_oversized_error(result)
                        }
                        _ => return Err(err),
                    }
                }
                replaced = true;
                buf.len = 0;
                if let Some(bytes) = &mut buf.bytes {
                    bytes.clear();
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// 真实传输失败或编解码报错均返回 `false` 断开连接；超限帧经 `fit_frame` 分页或转 `StreamResync`。
pub(in crate::gateway) async fn send_frame(channel: &dyn Channel, frame: ServerFrame) -> bool {
    match fit_frame(frame, FRAME_BUDGET, true) {
        Ok(Some(bytes)) => channel.send(bytes).await.is_ok(),
        Ok(None) => true,
        Err(err) => {
            tracing::warn!("编码服务端帧失败: {err}");
            false
        }
    }
}

#[cfg(test)]
#[path = "frame_fit_tests.rs"]
mod tests;
