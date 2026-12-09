//! 托管后台任务辅助模块：有界环形日志缓冲、跨平台 Shell 构造与进程组清理。

use std::path::Path;
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::Duration;

use tokio::process::Command;
use uuid::Uuid;

const MAX_LOG_BYTES: usize = 256 * 1024;
const PREVIEW_CHARS: usize = 160;

/// 固定上限的字节级环形日志缓存，防止长时任务内存失控。
#[derive(Default)]
pub(super) struct LogBuf {
    data: Vec<u8>,
    truncated: bool,
}

impl LogBuf {
    pub(super) fn append(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.data.extend_from_slice(chunk);
        if self.data.len() > MAX_LOG_BYTES {
            let mut excess = self.data.len() - MAX_LOG_BYTES;
            // 对齐 UTF-8 字符首字节，避免截断把多字节中文切半产生乱码。
            while excess < self.data.len() && (self.data[excess] & 0b1100_0000) == 0b1000_0000 {
                excess += 1;
            }
            self.data.drain(..excess);
            self.truncated = true;
        }
    }

    pub(super) fn text_and_truncated(&self, max_chars: usize) -> (String, bool) {
        let full = String::from_utf8_lossy(&self.data);
        let total = full.chars().count();
        if total <= max_chars {
            return (full.into_owned(), self.truncated);
        }
        let tail: String = full.chars().skip(total - max_chars).collect();
        (tail, true)
    }

    pub(super) fn preview(&self) -> String {
        let full = String::from_utf8_lossy(&self.data);
        let last_line = full
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let chars: Vec<char> = last_line.chars().collect();
        if chars.len() <= PREVIEW_CHARS {
            last_line.to_owned()
        } else {
            let mut s: String = chars[..PREVIEW_CHARS].iter().collect();
            s.push('…');
            s
        }
    }
}

pub(super) fn build_shell_command(command: &str, cwd: &Path) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(command).current_dir(cwd);
        cmd.process_group(0);
        cmd
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command).current_dir(cwd);
        cmd
    }
}

#[cfg_attr(not(unix), allow(unused_variables))]
pub(super) async fn terminate_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(p) = pid {
        let _ = Command::new("kill")
            .args(["-TERM", "--", &format!("-{p}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        // 宽限期满后向整棵进程组发送 SIGKILL，杜绝抗 SIGTERM 孙进程变孤儿泄漏。
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{p}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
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
