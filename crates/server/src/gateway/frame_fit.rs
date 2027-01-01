//! 服务端出站帧序列化预算控制与超限结构化降级（绝不静默丢弃事件并推进游标）。

use mesh_protocol::{ErrorCode, ErrorPayload, Event, Reply, RpcResult, ServerFrame};
use mesh_transport::Channel;

// 与传输层 32 MiB 明文上限之间留出余量，序列化过程中即限制缓冲区增长。
pub(super) const FRAME_BUDGET: usize = 32 * 1024 * 1024 - 64 * 1024;
const INITIAL_FRAME_BUF_CAPACITY: usize = 4096;
const DEGRADED_TOOL_TEXT_BYTES: usize = 16 * 1024;
const TIGHT_TOOL_TEXT_BYTES: usize = 2 * 1024;
const DEGRADED_TOOL_SUFFIX: &str = "\n…（输出超过单帧传输上限，已截断）";

/// 单个字符在 JSON 字符串字面量中转义后的字节长度（与 `serde_json` 编码规则一致）。
#[inline]
pub(super) fn json_char_escaped_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\x08' | '\x0c' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// 零堆分配统计字符串内容在 JSON 序列化后的字节长度（不含外层双引号）。
pub(super) fn json_escaped_len(text: &str) -> usize {
    text.chars().map(json_char_escaped_len).sum()
}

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

fn truncate_with_suffix(text: &mut String, max_json_bytes: usize, suffix: &str) -> bool {
    let mut total_json = 0usize;
    let mut exceeds = false;
    for ch in text.chars() {
        total_json = total_json.saturating_add(json_char_escaped_len(ch));
        if total_json > max_json_bytes {
            exceeds = true;
            break;
        }
    }
    if !exceeds {
        return false;
    }
    let suffix_json = json_escaped_len(suffix);
    let use_suffix = suffix_json > 0 && suffix_json < max_json_bytes;
    let body_budget = if use_suffix {
        max_json_bytes - suffix_json
    } else {
        max_json_bytes
    };
    let mut used = 0usize;
    let mut prefix_len = 0usize;
    for (idx, ch) in text.char_indices() {
        let len = json_char_escaped_len(ch);
        if used.saturating_add(len) > body_budget {
            break;
        }
        used = used.saturating_add(len);
        prefix_len = idx + ch.len_utf8();
    }
    text.truncate(prefix_len);
    if use_suffix {
        text.push_str(suffix);
    }
    true
}

fn degrade_oversized_event(event: &mut Event, text_budget: usize) -> bool {
    let mut changed = false;
    match event {
        Event::QueueUpdated { queue, .. } => {
            for msg in queue {
                for image in &mut msg.images {
                    if !image.data_base64.is_empty() {
                        image.data_base64.clear();
                        changed = true;
                    }
                }
            }
        }
        Event::UserMessage { text, images } | Event::UserSteered { text, images, .. } => {
            for image in images {
                if !image.data_base64.is_empty() {
                    image.data_base64.clear();
                    changed = true;
                }
            }
            changed |= truncate_with_suffix(text, text_budget, DEGRADED_TOOL_SUFFIX);
        }
        Event::TextDelta { text } | Event::ThinkingDelta { text } => {
            changed |= truncate_with_suffix(text, text_budget, DEGRADED_TOOL_SUFFIX);
        }
        Event::ToolStarted { input_summary, .. } => {
            changed |= truncate_with_suffix(input_summary, text_budget, DEGRADED_TOOL_SUFFIX);
        }
        Event::ToolFinished {
            output_summary,
            input_summary,
            ..
        } => {
            changed |= truncate_with_suffix(output_summary, text_budget, DEGRADED_TOOL_SUFFIX);
            if let Some(input) = input_summary.as_mut() {
                changed |= truncate_with_suffix(input, text_budget, DEGRADED_TOOL_SUFFIX);
            }
        }
        _ => {}
    }
    changed
}

fn trim_events_tail(events: &mut Vec<mesh_protocol::EventEnvelope>, has_more: &mut bool) -> bool {
    if events.len() <= 1 {
        return false;
    }
    let keep = (events.len() / 2).max(1);
    events.drain(..events.len() - keep);
    *has_more = true;
    true
}

fn degrade_oversized_reply(reply: &mut Reply, text_budget: usize, trim_lists: bool) -> bool {
    let mut changed = false;
    let tight = text_budget < DEGRADED_TOOL_TEXT_BYTES || trim_lists;
    match reply {
        Reply::SessionHistoryPage { events, has_more } => {
            for env in events.iter_mut() {
                changed |= degrade_oversized_event(&mut env.event, text_budget);
            }
            if trim_lists {
                changed |= trim_events_tail(events, has_more);
            }
        }
        Reply::CollabTurnEvents { events, has_more } => {
            for env in events.iter_mut() {
                changed |= degrade_oversized_event(&mut env.event, text_budget);
            }
            if trim_lists && events.len() > 1 {
                // 正向分页保留前半段，确保客户端用 `after_seq = last.seq` 续翻不丢间隙。
                let keep = (events.len() / 2).max(1);
                events.truncate(keep);
                *has_more = true;
                changed = true;
            }
        }
        Reply::SessionDetail {
            events,
            has_more,
            queue,
            ..
        } => {
            for env in events.iter_mut() {
                changed |= degrade_oversized_event(&mut env.event, text_budget);
            }
            for msg in queue {
                for image in &mut msg.images {
                    if !image.data_base64.is_empty() {
                        image.data_base64.clear();
                        changed = true;
                    }
                }
                if tight {
                    changed |=
                        truncate_with_suffix(&mut msg.text, text_budget, DEGRADED_TOOL_SUFFIX);
                }
            }
            if trim_lists {
                changed |= trim_events_tail(events, has_more);
            }
        }
        Reply::Sessions { sessions } => {
            for session in sessions.iter_mut() {
                if session.pending_summary.is_some() {
                    session.pending_summary = None;
                    changed = true;
                }
                if tight {
                    changed |= truncate_with_suffix(&mut session.title, 128.min(text_budget), "…");
                }
            }
            if trim_lists && sessions.len() > 1 {
                let keep = (sessions.len() / 2).max(1);
                sessions.truncate(keep);
                changed = true;
            }
        }
        _ => {}
    }
    changed
}

fn replace_with_oversized_error(result: &mut RpcResult) {
    *result = RpcResult::Err(ErrorPayload::new(
        ErrorCode::Workspace,
        "响应内容超过单帧传输上限",
    ));
}

fn step_response_degrade(result: &mut RpcResult, stage: &mut u8, trim_budget: &mut usize) {
    let RpcResult::Ok(reply) = result else {
        replace_with_oversized_error(result);
        *stage = 4;
        return;
    };
    if *stage == 0 {
        *stage = 1;
        if degrade_oversized_reply(reply, DEGRADED_TOOL_TEXT_BYTES, false) {
            return;
        }
    }
    if *stage == 1 {
        *stage = 2;
        if degrade_oversized_reply(reply, TIGHT_TOOL_TEXT_BYTES, false) {
            return;
        }
    }
    // stage >= 2：反复折半事件/会话列表并按需收紧单条文本 JSON 预算；
    // 无任何实际缩减时一步退出降级为超限错误，避免对不可裁剪大负载重复 32 MiB 序列化。
    *stage = 3;
    if degrade_oversized_reply(reply, *trim_budget, true) {
        return;
    }
    while *trim_budget > 0 {
        *trim_budget = if *trim_budget >= 4 {
            *trim_budget / 4
        } else {
            0
        };
        if degrade_oversized_reply(reply, *trim_budget, true) {
            return;
        }
    }
    replace_with_oversized_error(result);
    *stage = 4;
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
    let mut stage = 0u8;
    let mut trim_budget = TIGHT_TOOL_TEXT_BYTES;
    loop {
        match serde_json::to_writer(&mut buf, &frame) {
            Ok(()) => return Ok(Some(buf.bytes.unwrap_or_default())),
            Err(err) if err.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) => {
                match &mut frame {
                    ServerFrame::Event { envelope } => {
                        if stage == 0
                            && degrade_oversized_event(
                                &mut envelope.event,
                                DEGRADED_TOOL_TEXT_BYTES,
                            )
                        {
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
                    ServerFrame::Response { result, .. } if stage < 4 => {
                        step_response_degrade(result, &mut stage, &mut trim_budget);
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
