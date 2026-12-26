//! NDJSON 有界行读取与 UTF-8 安全 stderr 环形缓冲辅助。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::sync::{Mutex, watch};

pub(super) const STDERR_DRAIN: Duration = Duration::from_millis(100);
pub(super) const STDERR_CAP: usize = 8 * 1024;

pub(super) enum LineRead {
    Line,
    Oversized,
    Eof,
}

/// 超限立即断流，不能等待异常进程永远不发的换行符。
pub(super) async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<LineRead> {
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(if out.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line
            });
        }
        let newline = buf.iter().position(|&b| b == b'\n');
        let take = newline.map_or(buf.len(), |idx| idx + 1);
        if out.len().saturating_add(take) > max_bytes {
            out.clear();
            return Ok(LineRead::Oversized);
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(LineRead::Line);
        }
    }
}

/// 按 UTF-8 字符边界裁剪前缀字节，防止切断多字节字符产出 `U+FFFD` 乱码。
pub(super) fn trim_stderr_front(buf: &mut Vec<u8>, cap: usize) {
    if buf.len() <= cap {
        return;
    }
    let mut drop_bytes = buf.len() - cap;
    while drop_bytes < buf.len() && (buf[drop_bytes] & 0xC0) == 0x80 {
        drop_bytes += 1;
    }
    buf.drain(..drop_bytes);
}

pub(super) async fn append_stderr_bytes(target: &Mutex<Vec<u8>>, extra: &[u8]) {
    let mut guard = target.lock().await;
    if !guard.is_empty() && !guard.ends_with(b"\n") {
        guard.push(b'\n');
    }
    let reserve = extra.len().min(STDERR_CAP);
    if guard.len().saturating_add(reserve) > STDERR_CAP {
        let keep = STDERR_CAP.saturating_sub(reserve);
        trim_stderr_front(&mut guard, keep);
    }
    guard.extend_from_slice(extra);
    trim_stderr_front(&mut guard, STDERR_CAP);
}

pub(super) async fn collect_stderr<R: AsyncRead + Unpin>(
    mut reader: R,
    target: Arc<Mutex<Vec<u8>>>,
    oversized: Arc<AtomicBool>,
) {
    let mut chunk = [0u8; 1024];
    loop {
        let read = reader.read(&mut chunk).await;
        match read {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                // 超限断流原因写入后继续排空管道防 SIGPIPE，但不再追加挤掉 OVERSIZED_LINE_REASON。
                if oversized.load(Ordering::SeqCst) {
                    continue;
                }
                let mut guard = target.lock().await;
                guard.extend_from_slice(&chunk[..read]);
                trim_stderr_front(&mut guard, STDERR_CAP);
            }
        }
    }
}

/// 统一读取 stderr 快照，按需有界等待 `stderr_done` 确保进程退出尾部诊断不丢失。
pub(crate) async fn read_stderr_snapshot(
    stderr: &Mutex<Vec<u8>>,
    stderr_done: &mut watch::Receiver<bool>,
    wait_done: bool,
) -> String {
    if wait_done {
        let _ = tokio::time::timeout(STDERR_DRAIN, stderr_done.wait_for(|&ready| ready)).await;
    }
    let guard = stderr.lock().await;
    String::from_utf8_lossy(&guard).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn trim_stderr_front_preserves_utf8_boundaries() {
        // 每个中文字符占 3 字节；按字节截断容易切出 U+FFFD。
        let mut buf = "错误".repeat(20).into_bytes();
        trim_stderr_front(&mut buf, 10);
        let text = String::from_utf8(buf).expect("裁剪后必须是合法 UTF-8");
        assert!(!text.contains('\u{fffd}'));
        assert!(text.ends_with("错误"));
    }

    #[tokio::test]
    async fn oversized_reason_survives_trailing_stderr_and_bom_is_stripped() {
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let oversized = Arc::new(AtomicBool::new(true));
        let (mut tx, rx) = tokio::io::duplex(256);
        append_stderr_bytes(&stderr, "OVERSIZED_REASON".as_bytes()).await;
        let task = tokio::spawn(collect_stderr(rx, Arc::clone(&stderr), oversized));
        let flood = vec![b'x'; STDERR_CAP + 512];
        let _ = tx.write_all(&flood).await;
        drop(tx);
        task.await.expect("collect_stderr done");
        let text = String::from_utf8_lossy(&*stderr.lock().await).into_owned();
        assert!(text.contains("OVERSIZED_REASON"), "got: {text}");

        // BOM 行首 JSON 帧仍被正常解析。
        let ((w, _r), (mut peer_w, r)) = (tokio::io::duplex(256), tokio::io::duplex(256));
        let (ch, mut rx) = crate::stdio::ndjson::NdjsonChannel::from_streams(w, r);
        peer_w
            .write_all("\u{feff}{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n".as_bytes())
            .await
            .expect("write bom frame");
        let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("recv bom frame")
            .expect("some frame");
        assert_eq!(frame["id"], 1);
        ch.shutdown().await;
    }

    #[tokio::test]
    async fn oversized_line_wakes_in_flight_send_and_broken_pipe_marks_unwritable() {
        let ((w, _r), (mut peer_w, r)) = (tokio::io::duplex(256), tokio::io::duplex(64 * 1024));
        let (ch, mut rx) = crate::stdio::ndjson::NdjsonChannel::from_streams(w, r);
        tokio::spawn(async move {
            let chunk = vec![b'a'; 64 * 1024];
            for _ in 0..((16 * 1024 * 1024 / chunk.len()) + 2) {
                if peer_w.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("oversized close")
                .is_none()
        );
        assert!(ch.is_closed());
        assert!(!ch.is_writable());
        assert!(ch.send(&serde_json::json!({"late": true})).await.is_err());

        // BrokenPipe 保持 closed=false 以排空 stdout，但立刻标 is_writable()=false。
        let ((w2, r2), (_pw2, _pr2)) = (tokio::io::duplex(64), tokio::io::duplex(64));
        drop(r2);
        let (ch2, _rx2) = crate::stdio::ndjson::NdjsonChannel::from_streams(w2, _pr2);
        assert!(ch2.send(&serde_json::json!({"x": 1})).await.is_err());
        assert!(!ch2.is_writable());
        ch2.shutdown().await;
    }
}
