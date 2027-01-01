//! Codex 单轮流式草稿缓冲（区分正文与思考通道，思考通道免维护 `tail_anchor`，正文原地 `drain`）。

use mesh_protocol::StreamChannel;

/// 超限不再保留完整副本，仅保留尾部锚点供封口完成帧精确补尾。
pub(super) const MAX_PREFIX_BYTES: usize = 1024 * 1024;
const TAIL_ANCHOR_BYTES: usize = 1024;

pub(super) enum DraftBuffer {
    Text {
        prefix: Option<String>,
        tail_anchor: String,
    },
    Thinking,
}

pub(super) struct DraftItem {
    pub(super) id: Option<String>,
    pub(super) chars: usize,
    pub(super) bytes: usize,
    pub(super) buffer: DraftBuffer,
    pub(super) partially_sealed: bool,
}

impl DraftItem {
    pub(super) fn new(channel: StreamChannel, id: Option<&str>) -> Self {
        let buffer = match channel {
            StreamChannel::Text => DraftBuffer::Text {
                prefix: Some(String::new()),
                tail_anchor: String::new(),
            },
            StreamChannel::Thinking => DraftBuffer::Thinking,
        };
        Self {
            id: id.map(str::to_owned),
            chars: 0,
            bytes: 0,
            buffer,
            partially_sealed: false,
        }
    }

    pub(super) fn append(&mut self, id: Option<&str>, text: &str) {
        if self.id.is_none() {
            self.id = id.map(str::to_owned);
        }
        self.chars = self.chars.saturating_add(text.chars().count());
        self.bytes = self.bytes.saturating_add(text.len());
        let DraftBuffer::Text {
            prefix,
            tail_anchor,
        } = &mut self.buffer
        else {
            // Thinking 通道从不使用 tail_anchor，直接跳过字符串拷贝。
            return;
        };
        if let Some(buf) = prefix {
            if buf.len().saturating_add(text.len()) <= MAX_PREFIX_BYTES {
                buf.push_str(text);
            } else {
                tail_anchor.clear();
                tail_anchor.push_str(suffix_utf8(buf, TAIL_ANCHOR_BYTES));
                append_tail_anchor(tail_anchor, text);
                *prefix = None;
            }
        } else {
            append_tail_anchor(tail_anchor, text);
        }
    }

    pub(super) fn into_text_parts(self) -> (Option<String>, String) {
        match self.buffer {
            DraftBuffer::Text {
                prefix,
                tail_anchor,
            } => (prefix, tail_anchor),
            DraftBuffer::Thinking => (None, String::new()),
        }
    }

    #[cfg(test)]
    pub(super) fn prefix_is_none(&self) -> bool {
        match &self.buffer {
            DraftBuffer::Text { prefix, .. } => prefix.is_none(),
            DraftBuffer::Thinking => true,
        }
    }
}

pub(super) struct SealedDraft {
    pub(super) prefix: Option<String>,
    pub(super) total_bytes: usize,
    pub(super) tail_anchor: String,
}

fn suffix_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) && start < s.len() {
        start += 1;
    }
    &s[start..]
}

fn append_tail_anchor(anchor: &mut String, text: &str) {
    if text.len() >= TAIL_ANCHOR_BYTES {
        anchor.clear();
        anchor.push_str(suffix_utf8(text, TAIL_ANCHOR_BYTES));
        return;
    }
    anchor.push_str(text);
    if anchor.len() > TAIL_ANCHOR_BYTES {
        let mut drop_len = anchor.len() - TAIL_ANCHOR_BYTES;
        while drop_len < anchor.len() && !anchor.is_char_boundary(drop_len) {
            drop_len += 1;
        }
        anchor.drain(..drop_len);
    }
}
