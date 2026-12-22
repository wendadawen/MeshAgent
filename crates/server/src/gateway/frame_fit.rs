//! 服务端出站帧序列化预算控制与超限结构化降级（绝不静默丢弃事件并推进游标）。

use mesh_protocol::{ErrorCode, ErrorPayload, Event, RpcResult, ServerFrame};
use mesh_transport::Channel;

// 与传输层 32 MiB 明文上限之间留出余量，序列化过程中即限制缓冲区增长。
pub(super) const FRAME_BUDGET: usize = 32 * 1024 * 1024 - 64 * 1024;
const DEGRADED_TOOL_TEXT_BYTES: usize = 16 * 1024;
const DEGRADED_TOOL_SUFFIX: &str = "\n…（输出超过单帧传输上限，已截断）";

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

/// 零堆分配统计任意可序列化值的 JSON 字节数（复用 `FrameBuffer`）。
pub(super) fn serialized_len<T: serde::Serialize>(value: &T) -> usize {
    let mut buf = FrameBuffer {
        bytes: None,
        len: 0,
        budget: usize::MAX,
    };
    let _ = serde_json::to_writer(&mut buf, value);
    buf.len
}

fn truncate_utf8_bytes(text: &mut String, max_bytes: usize, suffix: &str) -> bool {
    if text.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(suffix);
    true
}

fn degrade_oversized_event(event: &mut Event) -> bool {
    let mut changed = false;
    match event {
        Event::QueueUpdated { queue, .. } => {
            for image in queue.iter_mut().flat_map(|msg| &mut msg.images) {
                if !image.data_base64.is_empty() {
                    image.data_base64.clear();
                    changed = true;
                }
            }
        }
        Event::UserMessage { images, .. } | Event::UserSteered { images, .. } => {
            for image in images {
                if !image.data_base64.is_empty() {
                    image.data_base64.clear();
                    changed = true;
                }
            }
        }
        Event::ToolFinished {
            output_summary,
            input_summary,
            ..
        } => {
            changed |= truncate_utf8_bytes(
                output_summary,
                DEGRADED_TOOL_TEXT_BYTES,
                DEGRADED_TOOL_SUFFIX,
            );
            if let Some(input) = input_summary.as_mut() {
                changed |=
                    truncate_utf8_bytes(input, DEGRADED_TOOL_TEXT_BYTES, DEGRADED_TOOL_SUFFIX);
            }
        }
        _ => {}
    }
    changed
}

pub(super) fn fit_frame(
    mut frame: ServerFrame,
    budget: usize,
    keep_bytes: bool,
) -> serde_json::Result<Option<Vec<u8>>> {
    let mut buf = FrameBuffer {
        bytes: keep_bytes.then(Vec::new),
        len: 0,
        budget,
    };
    let mut stage = 0u8;
    loop {
        match serde_json::to_writer(&mut buf, &frame) {
            Ok(()) => return Ok(Some(buf.bytes.unwrap_or_default())),
            Err(err) if err.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
                match &mut frame {
                    ServerFrame::Event { envelope } => {
                        if stage == 0 && degrade_oversized_event(&mut envelope.event) {
                            stage = 1;
                        } else if stage <= 1 && keep_bytes && envelope.seq > 0 {
                            let latest_seq = envelope.seq;
                            tracing::warn!(
                                seq = latest_seq,
                                "单条事件超过传输上限，改发 StreamResync 避免静默丢帧"
                            );
                            frame = ServerFrame::StreamResync { latest_seq };
                            stage = 2;
                        } else {
                            return Ok(None);
                        }
                    }
                    ServerFrame::StreamResync { .. } => return Ok(None),
                    ServerFrame::Response { result, .. } if stage == 0 => {
                        *result = RpcResult::Err(ErrorPayload::new(
                            ErrorCode::Workspace,
                            "响应内容超过单帧传输上限",
                        ));
                        stage = 1;
                    }
                    _ => return Err(err),
                }
                buf.len = 0;
                if let Some(bytes) = &mut buf.bytes {
                    bytes.clear();
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// 真实传输失败或编解码报错均返回 `false` 断开连接；超限帧经 `fit_frame` 降级或转 `StreamResync`。
pub(super) async fn send_frame(channel: &dyn Channel, frame: ServerFrame) -> bool {
    match fit_frame(frame, FRAME_BUDGET, true) {
        Ok(Some(bytes)) => channel.send(bytes).await.is_ok(),
        Ok(None) => true,
        Err(err) => {
            tracing::warn!("编码服务端帧失败: {err}");
            false
        }
    }
}
