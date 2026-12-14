//! 托管后台任务辅助模块：有界环形日志缓冲、跨平台 Shell 构造与进程组清理。

use std::path::Path;

use tokio::process::Command;
use uuid::Uuid;

const MAX_LOG_BYTES: usize = 256 * 1024;

/// 固定上限的字节级环形日志缓存，防止长时任务内存失控。
#[derive(Default)]
pub(super) struct LogBuf {
    data: Vec<u8>,
    truncated: bool,
}

impl LogBuf {
    pub(super) fn from_persisted(text: &str, truncated: bool) -> Self {
        let mut buf = Self {
            data: Vec::new(),
            truncated,
        };
        buf.append(text.as_bytes());
        buf
    }

    pub(super) fn append(&mut self, chunk: &[u8]) {
        // 逻辑上始终只显示最后一份容量；物理缓存到达两倍水位才整体搬移。
        if chunk.len() >= MAX_LOG_BYTES {
            self.truncated |= !self.data.is_empty() || chunk.len() > MAX_LOG_BYTES;
            self.data.clear();
            let start = align_utf8_start(chunk, chunk.len() - MAX_LOG_BYTES);
            self.data.extend_from_slice(&chunk[start..]);
            return;
        }
        let len = self.data.len() + chunk.len();
        self.truncated |= len > MAX_LOG_BYTES;
        if len >= 2 * MAX_LOG_BYTES {
            let excess = align_utf8_start(&self.data, len - MAX_LOG_BYTES);
            self.data.drain(..excess);
        }
        self.data.extend_from_slice(chunk);
    }

    pub(super) fn append_line(&mut self, line: &str) {
        if line.is_empty() {
            return;
        }
        if !self.data.is_empty() && !self.data.ends_with(b"\n") {
            self.append(b"\n");
        }
        self.append(line.as_bytes());
        if !line.ends_with('\n') {
            self.append(b"\n");
        }
    }

    pub(super) fn persisted_tail(&self, max_bytes: usize) -> (String, bool) {
        let max_bytes = max_bytes.min(MAX_LOG_BYTES);
        if self.data.len() <= max_bytes {
            return (
                String::from_utf8_lossy(&self.data).into_owned(),
                self.truncated,
            );
        }
        let start = align_utf8_start(&self.data, self.data.len() - max_bytes);
        (
            String::from_utf8_lossy(&self.data[start..]).into_owned(),
            true,
        )
    }

    pub(super) fn text_and_truncated(&self, max_chars: usize) -> (String, bool) {
        let offset = self.data.len().saturating_sub(MAX_LOG_BYTES);
        let start = if offset == 0 {
            0
        } else {
            align_utf8_start(&self.data, offset)
        };
        let full = String::from_utf8_lossy(&self.data[start..]);
        let total = full.chars().count();
        if total <= max_chars {
            return (full.into_owned(), self.truncated);
        }
        let tail: String = full.chars().skip(total - max_chars).collect();
        (tail, true)
    }
}

/// 将字节偏移向前对齐到 UTF-8 字符首字节，避免切半多字节字符。
fn align_utf8_start(bytes: &[u8], mut offset: usize) -> usize {
    let end = offset.saturating_add(3).min(bytes.len());
    while offset < end && (bytes[offset] & 0b1100_0000) == 0b1000_0000 {
        offset += 1;
    }
    offset
}

pub(super) fn build_shell_command(command: &str, cwd: &Path) -> Command {
    #[cfg(unix)]
    let (shell, option) = ("/bin/sh", "-c");
    #[cfg(windows)]
    let (shell, option) = ("cmd", "/C");
    let mut cmd = mesh_execution::background_command(Path::new(shell), cwd);
    cmd.arg(option).arg(command);
    cmd
}

pub(super) fn short_task_id(prefix: &str) -> String {
    let raw = Uuid::new_v4().simple().to_string();
    format!("{prefix}-{}", &raw[..8])
}

pub(super) fn clean_name(name: Option<String>, fallback: &str) -> String {
    if let Some(n) = name.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
        return n.chars().take(60).collect();
    }
    let single = fallback.lines().next().unwrap_or("").trim();
    let chars: Vec<char> = single.chars().collect();
    if chars.len() <= 48 {
        single.to_owned()
    } else {
        let mut s: String = chars[..48].iter().collect();
        s.push('…');
        s
    }
}

pub(super) fn format_elapsed(ms: i64) -> String {
    let secs = (ms.max(0) / 1000) as u64;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_delays_compaction_but_keeps_visible_limit() {
        let mut log = LogBuf::default();
        log.append(&vec![b'a'; MAX_LOG_BYTES]);
        log.append(b"b");
        assert_eq!(log.data.len(), MAX_LOG_BYTES + 1);
        let (text, truncated) = log.text_and_truncated(usize::MAX);
        assert!(truncated && text.ends_with('b'));
        assert_eq!(text.len(), MAX_LOG_BYTES);
        log.append(&vec![b'c'; MAX_LOG_BYTES - 1]);
        assert_eq!(log.data.len(), MAX_LOG_BYTES);
        assert_eq!(log.data[0], b'b');
        assert_eq!(align_utf8_start(&[0x80; 16], 2), 5);
        assert_eq!(align_utf8_start("🚀尾".as_bytes(), 1), 4);
    }
}
