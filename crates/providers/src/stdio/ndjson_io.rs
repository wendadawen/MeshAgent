//! NDJSON 有界行读取与 UTF-8 安全 stderr 环形缓冲辅助。

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, watch};

pub(super) const STDERR_DRAIN: Duration = Duration::from_millis(100);
pub(super) const STDERR_CAP: usize = 8 * 1024;

type BoundedFrame<T> = (T, usize, Option<OwnedSemaphorePermit>);

/// 带帧数与总字节预算双重上限的异步入站发送端（仅用于进程内通道背压，防大帧洪泛 OOM）。
pub(crate) struct BoundedTx<T> {
    tx: mpsc::Sender<BoundedFrame<T>>,
    budget: Arc<Semaphore>,
    max_bytes: usize,
}

impl<T> BoundedTx<T> {
    pub(super) async fn acquire_permit(&self, bytes: usize) -> Option<OwnedSemaphorePermit> {
        if bytes == 0 || self.max_bytes == 0 {
            return None;
        }
        let permits = u32::try_from(bytes.min(self.max_bytes)).unwrap_or(u32::MAX);
        Arc::clone(&self.budget)
            .acquire_many_owned(permits)
            .await
            .ok()
    }

    pub(super) async fn send_with_permit(
        &self,
        item: T,
        wire_bytes: usize,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<(), mpsc::error::SendError<BoundedFrame<T>>> {
        self.tx.send((item, wire_bytes, permit)).await
    }

    pub(super) async fn closed(&self) {
        self.tx.closed().await;
    }
}

/// 带字节预算自动归还的异步入站接收端：消费者取出消息并处理后释放对应信号量额度。
pub(crate) struct BoundedRx<T> {
    rx: mpsc::Receiver<BoundedFrame<T>>,
}

impl<T> BoundedRx<T> {
    pub(crate) async fn recv(&mut self) -> Option<T> {
        self.rx.recv().await.map(|(item, _, _permit)| item)
    }

    /// 同步取出消息及其原始线缆字节长度，供上层 JSON-RPC 复用免除整棵 AST 二次遍历估算。
    pub(crate) async fn recv_with_bytes(&mut self) -> Option<(T, usize)> {
        self.rx
            .recv()
            .await
            .map(|(item, wire_bytes, _permit)| (item, wire_bytes))
    }
}

#[cfg(test)]
pub(crate) fn test_bounded_channel<T>(cap: usize) -> (mpsc::Sender<BoundedFrame<T>>, BoundedRx<T>) {
    let (tx, rx) = mpsc::channel(cap);
    (tx, BoundedRx { rx })
}

pub(super) fn bounded_channel<T>(cap: usize, max_bytes: usize) -> (BoundedTx<T>, BoundedRx<T>) {
    let (tx, rx) = mpsc::channel(cap);
    let budget = Arc::new(Semaphore::new(max_bytes));
    (
        BoundedTx {
            tx,
            budget,
            max_bytes,
        },
        BoundedRx { rx },
    )
}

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

/// 同步回收已发 `SIGKILL` 的子进程，防止 Tokio runtime 停机后遗留 `<defunct>` 僵尸 PID。
pub(super) fn reap_child_sync(mut child: Child) {
    if let Some(pid) = child.id() {
        mesh_execution::kill_process_group_now(pid);
    }
    let _ = child.start_kill();
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    // Tokio runtime 存活时交由异步任务 wait，避免在 Drop 内忙自旋或阻塞 worker 线程。
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            let _ = child.wait().await;
        });
        return;
    }
    // 无 runtime 时按短退避轮询回收，避免 100% CPU 自旋且防止遗留 `<defunct>` 僵尸 PID。
    let deadline = Instant::now() + Duration::from_millis(200);
    let mut backoff = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    return;
                }
                std::thread::sleep(backoff.min(deadline - now));
                backoff = (backoff * 2).min(Duration::from_millis(5));
            }
        }
    }
}

/// 将 JSON 字符串字面量内的孤立 UTF-16 代理转义（`\uD800`–`\uDFFF`）替换为 `\uFFFD`，
/// 避免 `serde_json` 解析失败丢弃整帧（保留合法代理对与已转义的 `\\u...`）。
pub(super) fn sanitize_lone_surrogates(input: &str) -> Cow<'_, str> {
    if !input.contains("\\u") {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out: Option<Vec<u8>> = None;
    let mut in_string = false;
    let mut copied = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if !in_string {
            if b == b'"' {
                in_string = true;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = false;
            i += 1;
            continue;
        }
        if b != b'\\' {
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() {
            break;
        }
        if bytes[i + 1] != b'u' {
            i += 2;
            continue;
        }
        let Some(unit) = parse_u16_escape(bytes, i) else {
            i += 2;
            continue;
        };
        if (0xD800..=0xDBFF).contains(&unit) {
            if let Some(low) = parse_u16_escape(bytes, i + 6)
                && (0xDC00..=0xDFFF).contains(&low)
            {
                // 合法 UTF-16 代理对，原样保留。
                i += 12;
                continue;
            }
            let buf = out.get_or_insert_with(|| Vec::with_capacity(bytes.len()));
            buf.extend_from_slice(&bytes[copied..i]);
            buf.extend_from_slice(br"\uFFFD");
            i += 6;
            copied = i;
        } else if (0xDC00..=0xDFFF).contains(&unit) {
            let buf = out.get_or_insert_with(|| Vec::with_capacity(bytes.len()));
            buf.extend_from_slice(&bytes[copied..i]);
            buf.extend_from_slice(br"\uFFFD");
            i += 6;
            copied = i;
        } else {
            i += 6;
        }
    }

    match out {
        Some(mut buf) => {
            buf.extend_from_slice(&bytes[copied..]);
            match String::from_utf8(buf) {
                Ok(s) => Cow::Owned(s),
                Err(_) => Cow::Borrowed(input),
            }
        }
        None => Cow::Borrowed(input),
    }
}

fn parse_u16_escape(bytes: &[u8], start: usize) -> Option<u16> {
    if start + 6 > bytes.len() || bytes[start] != b'\\' || bytes[start + 1] != b'u' {
        return None;
    }
    let hex = std::str::from_utf8(&bytes[start + 2..start + 6]).ok()?;
    u16::from_str_radix(hex, 16).ok()
}

/// 按 UTF-8 字符边界裁剪前缀字节，防止切断多字节字符产出 `U+FFFD` 乱码；
/// 最多跳过 3 个续接字节，避免连续非法 `0x80` 字节将整个缓冲排空为 0B。
pub(super) fn trim_stderr_front(buf: &mut Vec<u8>, cap: usize) {
    if buf.len() <= cap {
        return;
    }
    let mut drop_bytes = buf.len() - cap;
    let mut skipped = 0usize;
    while drop_bytes < buf.len() && skipped < 3 && (buf[drop_bytes] & 0xC0) == 0x80 {
        drop_bytes += 1;
        skipped += 1;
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

/// 统一读取 stderr 快照，按需有界等待 `stderr_done` 确保进程退出尾部诊断不丢失；
/// 防止 `from_utf8_lossy` 将非法字节 3× 膨胀突破 `STDERR_CAP`。
pub(crate) async fn read_stderr_snapshot(
    stderr: &Mutex<Vec<u8>>,
    stderr_done: &mut watch::Receiver<bool>,
    wait_done: bool,
) -> String {
    if wait_done {
        let _ = tokio::time::timeout(STDERR_DRAIN, stderr_done.wait_for(|&ready| ready)).await;
    }
    let guard = stderr.lock().await;
    let text = String::from_utf8_lossy(&guard);
    let trimmed = text.trim();
    if trimmed.len() <= STDERR_CAP {
        trimmed.to_string()
    } else {
        let mut start = trimmed.len() - STDERR_CAP;
        while start < trimmed.len() && !trimmed.is_char_boundary(start) {
            start += 1;
        }
        trimmed[start..].to_string()
    }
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
        let text = String::from_utf8_lossy(&stderr.lock().await).into_owned();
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
