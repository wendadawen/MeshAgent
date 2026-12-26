//! Codex `item/commandExecution/outputDelta` 按 `itemId` 的有界 UTF-8 输出缓冲。
//!
//! 防止长命令流式输出撑爆内存；在 `item/completed` 缺失 `aggregatedOutput` 时回填真实输出。

use std::collections::HashMap;

/// 单条命令累计输出上限（UTF-8 字节）。
pub(crate) const MAX_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
/// 同时跟踪的未完成命令条目上限，对齐 Claude `MAX_PENDING_EDITS` 防并发工具过早丢输出（V50-991）。
const MAX_TRACKED_ITEMS: usize = 512;

/// 维护单轮内各命令的增量输出缓冲，随完成/重置及时释放。
#[derive(Default)]
pub(crate) struct CommandOutputBuffer {
    entries: HashMap<String, String>,
}

impl CommandOutputBuffer {
    /// 追加一条命令增量；超出字节上限时按 UTF-8 字符边界安全截断并停止继续扩容。
    pub(crate) fn append(&mut self, item_id: &str, delta: &str) {
        if item_id.is_empty() || delta.is_empty() {
            return;
        }
        if !self.entries.contains_key(item_id) && self.entries.len() >= MAX_TRACKED_ITEMS {
            return;
        }
        let buf = self.entries.entry(item_id.to_owned()).or_default();
        if buf.len() >= MAX_COMMAND_OUTPUT_BYTES {
            return;
        }
        let remain = MAX_COMMAND_OUTPUT_BYTES - buf.len();
        if delta.len() <= remain {
            buf.push_str(delta);
        } else {
            let cut = floor_char_boundary(delta, remain);
            if cut > 0 {
                buf.push_str(&delta[..cut]);
            }
        }
    }

    /// 取出并移除指定命令的累计输出。
    pub(crate) fn take(&mut self, item_id: &str) -> Option<String> {
        let output = self.entries.remove(item_id)?;
        (!output.trim().is_empty()).then_some(output)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 向下对齐至合法 UTF-8 字符边界，避免多字节字符切片 panic。
fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::CommandOutputBuffer;

    #[test]
    fn v50_991_tracks_more_than_64_concurrent_items() {
        let mut buf = CommandOutputBuffer::default();
        for i in 0..80 {
            buf.append(&format!("cmd-{i}"), &format!("out-{i}"));
        }
        assert_eq!(buf.take("cmd-79").as_deref(), Some("out-79"));
        assert_eq!(buf.take("cmd-0").as_deref(), Some("out-0"));
    }
}
