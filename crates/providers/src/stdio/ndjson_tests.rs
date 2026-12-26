use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::sync::{oneshot, watch};

use super::*;
use crate::stdio::jsonrpc::{JsonRpcClient, RpcInbound};

const WAIT: Duration = Duration::from_secs(1);
const SHORT_WRITE_TIMEOUT: Duration = Duration::from_millis(30);

struct DropFlag(watch::Sender<bool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        let _ = self.0.send(true);
    }
}

fn drop_pair() -> (DropFlag, watch::Receiver<bool>) {
    let (tx, rx) = watch::channel(false);
    (DropFlag(tx), rx)
}

async fn within<T>(fut: impl Future<Output = T>, label: &str) -> T {
    tokio::time::timeout(WAIT, fut)
        .await
        .unwrap_or_else(|_| panic!("{label}: timed out"))
}

#[derive(Clone, Copy)]
enum WriteMode {
    PassThrough,
    FailWrite(io::ErrorKind),
    FailFlush(io::ErrorKind),
    StallAfterPartial,
}

type SharedMode = Arc<StdMutex<WriteMode>>;
type SharedSignal = Arc<StdMutex<Option<oneshot::Sender<()>>>>;

struct ScriptedWriter<W> {
    inner: W,
    mode: SharedMode,
    partial_written: bool,
    stalled_tx: SharedSignal,
    _drop: DropFlag,
}

impl<W> ScriptedWriter<W> {
    fn new(inner: W) -> (Self, SharedMode, SharedSignal, watch::Receiver<bool>) {
        let mode = Arc::new(StdMutex::new(WriteMode::PassThrough));
        let stalled_tx = Arc::new(StdMutex::new(None));
        let (flag, watch) = drop_pair();
        let w = Self {
            inner,
            mode: Arc::clone(&mode),
            partial_written: false,
            stalled_tx: Arc::clone(&stalled_tx),
            _drop: flag,
        };
        (w, mode, stalled_tx, watch)
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ScriptedWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mode = *self.mode.lock().expect("lock write mode");
        match mode {
            WriteMode::PassThrough | WriteMode::FailFlush(_) => {
                Pin::new(&mut self.inner).poll_write(cx, buf)
            }
            WriteMode::FailWrite(kind) => {
                Poll::Ready(Err(io::Error::new(kind, "injected write error")))
            }
            WriteMode::StallAfterPartial => {
                if !self.partial_written && buf.len() > 1 {
                    self.partial_written = true;
                    Poll::Ready(Ok(1))
                } else {
                    if let Some(tx) = self.stalled_tx.lock().expect("lock stalled_tx").take() {
                        let _ = tx.send(());
                    }
                    Poll::Pending
                }
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mode = *self.mode.lock().expect("lock write mode");
        match mode {
            WriteMode::FailFlush(kind) => {
                Poll::Ready(Err(io::Error::new(kind, "injected flush error")))
            }
            WriteMode::StallAfterPartial => Poll::Pending,
            _ => Pin::new(&mut self.inner).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct TrackedReader<R> {
    inner: R,
    bytes_read: AtomicUsize,
    threshold: Option<(usize, Option<oneshot::Sender<()>>)>,
    _drop: DropFlag,
}

impl<R> TrackedReader<R> {
    fn new(
        inner: R,
        threshold: Option<(usize, oneshot::Sender<()>)>,
    ) -> (Self, watch::Receiver<bool>) {
        let (flag, watch) = drop_pair();
        let r = Self {
            inner,
            bytes_read: AtomicUsize::new(0),
            threshold: threshold.map(|(n, tx)| (n, Some(tx))),
            _drop: flag,
        };
        (r, watch)
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for TrackedReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let delta = buf.filled().len().saturating_sub(before);
            if delta > 0 {
                let total = self.bytes_read.fetch_add(delta, Ordering::SeqCst) + delta;
                if let Some((limit, slot)) = self.threshold.as_mut()
                    && total >= *limit
                    && let Some(tx) = slot.take()
                {
                    let _ = tx.send(());
                }
            }
        }
        poll
    }
}

struct PendingReader;
impl AsyncRead for PendingReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

struct Resources {
    writer: watch::Receiver<bool>,
    reader: watch::Receiver<bool>,
    stderr: watch::Receiver<bool>,
}

impl Resources {
    async fn assert_all_released(mut self) {
        for (label, rx) in [
            ("writer", &mut self.writer),
            ("reader", &mut self.reader),
            ("stderr", &mut self.stderr),
        ] {
            within(rx.wait_for(|&dropped| dropped), label)
                .await
                .unwrap_or_else(|_| panic!("{label} watch closed before drop"));
        }
    }

    fn assert_none_released(&self) {
        assert!(!*self.writer.borrow());
        assert!(!*self.reader.borrow());
        assert!(!*self.stderr.borrow());
    }
}

struct Setup {
    channel: NdjsonChannel,
    rx: mpsc::Receiver<Value>,
    mode: SharedMode,
    stalled_tx: SharedSignal,
    server_r: tokio::io::ReadHalf<tokio::io::DuplexStream>,
    server_w: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    res: Resources,
}

fn build_setup(
    write_timeout: Duration,
    duplex_buf: usize,
    read_threshold: Option<(usize, oneshot::Sender<()>)>,
) -> Setup {
    let (client_io, server_io) = tokio::io::duplex(duplex_buf);
    let (client_r, client_w) = tokio::io::split(client_io);
    let (server_r, server_w) = tokio::io::split(server_io);
    let (writer, mode, stalled_tx, w_watch) = ScriptedWriter::new(client_w);
    let (reader, r_watch) = TrackedReader::new(client_r, read_threshold);
    let (stderr, e_watch) = TrackedReader::new(PendingReader, None);
    let (channel, rx) =
        NdjsonChannel::from_parts(Box::new(writer), reader, Some(stderr), None, write_timeout);
    Setup {
        channel,
        rx,
        mode,
        stalled_tx,
        server_r,
        server_w,
        res: Resources {
            writer: w_watch,
            reader: r_watch,
            stderr: e_watch,
        },
    }
}

async fn next_json(
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
) -> Value {
    let raw = within(lines.next_line(), "read line")
        .await
        .expect("read line ok")
        .expect("line exists");
    serde_json::from_str(&raw).expect("valid json line")
}

async fn assert_rpc_failed_and_closed(
    pending: tokio::task::JoinHandle<Result<Value, ProviderError>>,
    inbound: &mut mpsc::Receiver<RpcInbound>,
) {
    let res = within(pending, "pending request").await.expect("join");
    assert!(res.is_err(), "pending request should fail, got: {res:?}");
    let closed = within(inbound.recv(), "closed signal").await;
    assert!(matches!(closed, Some(RpcInbound::Closed { .. })));
}

#[test]
fn tool_samples_bound_bursts_and_total_per_turn() {
    let mut samples = ToolSamples::default();
    let start = Instant::now();
    assert!(samples.take(start));
    assert!(!samples.take(start + Duration::from_secs(2)));
    for tick in 1..ToolSamples::LIMIT {
        assert!(samples.take(start + Duration::from_secs(5 * u64::from(tick))));
    }
    assert!(!samples.take(start + Duration::from_secs(3600)));
}

#[tokio::test]
async fn roundtrips_ndjson_and_oversized_unterminated_line_fails_without_eof() {
    let (channel, mut rx, mut peer) = crate::test_support::duplex_ndjson_raw(4096);
    channel
        .send(&json!({"hello": "world"}))
        .await
        .expect("send should succeed");
    assert_eq!(peer.recv().await, json!({"hello": "world"}));
    peer.send_raw("plain noise\n{\"ok\":true}\n").await;
    assert_eq!(rx.recv().await, Some(json!({"ok": true})));
    channel.shutdown().await;
    assert!(channel.is_closed());

    let (mut tx, rx) = tokio::io::duplex(32);
    tx.write_all(b"12345").await.unwrap();
    let mut reader = BufReader::new(rx);
    let mut out = Vec::new();
    assert!(matches!(
        within(read_bounded_line(&mut reader, &mut out, 4), "超长无换行").await,
        Ok(LineRead::Oversized)
    ));
}

#[tokio::test]
async fn write_timeout_fails_pending_request_and_releases_only_owned_resources() {
    let a = build_setup(SHORT_WRITE_TIMEOUT, 8192, None);
    let b = build_setup(SHORT_WRITE_TIMEOUT, 8192, None);
    let (_sw_a, mut sw_b) = (a.server_w, b.server_w);

    let (rpc_a, mut inbound_a) = JsonRpcClient::new(a.channel, a.rx);
    let (rpc_b, _inbound_b) = JsonRpcClient::new(b.channel, b.rx);
    let (rpc_a, rpc_b) = (Arc::new(rpc_a), Arc::new(rpc_b));

    let pending_a = tokio::spawn({
        let rpc = Arc::clone(&rpc_a);
        async move { rpc.call("session/prompt", json!({"n": 1}), None).await }
    });
    let pending_b = tokio::spawn({
        let rpc = Arc::clone(&rpc_b);
        async move { rpc.call("session/prompt", json!({"n": 2}), None).await }
    });

    let mut lines_a = BufReader::new(a.server_r).lines();
    assert_eq!(next_json(&mut lines_a).await["method"], "session/prompt");
    let mut lines_b = BufReader::new(b.server_r).lines();
    let req_b = next_json(&mut lines_b).await;

    *a.mode.lock().expect("set stall") = WriteMode::StallAfterPartial;
    let err = rpc_a
        .notify("session/cancel", json!({}))
        .await
        .expect_err("write timeout must fail");
    assert!(err.to_string().contains("超时"), "got: {err}");
    assert!(rpc_a.is_closed());
    assert_rpc_failed_and_closed(pending_a, &mut inbound_a).await;
    a.res.assert_all_released().await;

    // 另一条独立连接 B 不受影响。
    assert!(!rpc_b.is_closed());
    b.res.assert_none_released();
    let reply = format!(
        "{}\n",
        serde_json::to_string(
            &json!({"jsonrpc": "2.0", "id": req_b["id"], "result": {"ok": true}})
        )
        .expect("ser reply")
    );
    sw_b.write_all(reply.as_bytes()).await.expect("write");
    sw_b.flush().await.expect("flush");
    let val = within(pending_b, "pending b")
        .await
        .expect("join b")
        .expect("rpc b ok");
    assert_eq!(val["ok"], true);
    rpc_b.shutdown().await;
    b.res.assert_all_released().await;
}

#[tokio::test]
async fn write_error_fails_pending_request_and_broken_pipe_allows_stdout_drain() {
    for mode in [
        WriteMode::FailWrite(io::ErrorKind::ConnectionReset),
        WriteMode::FailFlush(io::ErrorKind::ConnectionReset),
    ] {
        let s = build_setup(WRITE_TIMEOUT, 8192, None);
        let _sw = s.server_w;
        let (rpc, mut inbound) = JsonRpcClient::new(s.channel, s.rx);
        let rpc = Arc::new(rpc);

        let pending = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move { rpc.call("session/prompt", json!({}), None).await }
        });
        let mut lines = BufReader::new(s.server_r).lines();
        let _ = next_json(&mut lines).await;

        *s.mode.lock().expect("set error mode") = mode;
        let err = rpc
            .notify("session/cancel", json!({}))
            .await
            .expect_err("pipe write error must fail");
        assert!(err.to_string().contains("写入子进程失败"), "got: {err}");
        assert!(rpc.is_closed());
        assert_rpc_failed_and_closed(pending, &mut inbound).await;
        s.res.assert_all_released().await;
        assert!(rpc.notify("after/close", json!({})).await.is_err());
    }

    // 1) BrokenPipe 放行 stdout 排空至 EOF。
    let s = build_setup(WRITE_TIMEOUT, 8192, None);
    let (mut rx, mut sw, sr) = (s.rx, s.server_w, s.server_r);
    *s.mode.lock().expect("mode") = WriteMode::FailWrite(io::ErrorKind::BrokenPipe);
    let err = s
        .channel
        .send(&json!({"subtype":"initialize"}))
        .await
        .expect_err("broken pipe");
    assert!(err.to_string().contains("写入子进程失败") && !s.channel.is_closed());
    sw.write_all(b"{\"type\":\"result\",\"is_error\":true}\n")
        .await
        .expect("write");
    sw.shutdown().await.expect("shutdown");
    drop((sw, sr));
    assert_eq!(
        within(rx.recv(), "trailing").await,
        Some(json!({"type":"result","is_error":true}))
    );
    assert_eq!(within(rx.recv(), "eof").await, None);
    s.res.assert_all_released().await;

    // 2) BrokenPipe 置空 writer 后再次 send 必须拒绝写入且保持 stdout 排空至看门狗到期收敛（V50-101）。
    let mut s2 = build_setup(WRITE_TIMEOUT, 8192, None);
    s2.channel.set_broken_pipe_grace(Duration::from_millis(20));
    let (_sw2, _sr2, mut rx2) = (s2.server_w, s2.server_r, s2.rx);
    *s2.mode.lock().expect("mode") = WriteMode::FailWrite(io::ErrorKind::BrokenPipe);
    assert!(s2.channel.send(&json!({"a":1})).await.is_err() && !s2.channel.is_closed());
    assert!(!s2.channel.is_writable());
    assert!(s2.channel.send(&json!({"b":2})).await.is_err() && !s2.channel.is_closed());
    assert_eq!(within(rx2.recv(), "watchdog after second send").await, None);
    assert!(s2.channel.is_closed());
    s2.res.assert_all_released().await;

    // 3) BrokenPipe 后若 stdout 滞留不 EOF，有界看门狗到期必须强制收敛防僵死。
    let mut s3 = build_setup(WRITE_TIMEOUT, 8192, None);
    s3.channel.set_broken_pipe_grace(Duration::from_millis(20));
    let (_sw3, _sr3, mut rx3) = (s3.server_w, s3.server_r, s3.rx);
    *s3.mode.lock().expect("mode") = WriteMode::FailWrite(io::ErrorKind::BrokenPipe);
    assert!(s3.channel.send(&json!({"a":1})).await.is_err());
    assert_eq!(
        within(rx3.recv(), "watchdog closes stalled stdout").await,
        None
    );
    assert!(s3.channel.is_closed());
    s3.res.assert_all_released().await;
}

#[tokio::test]
async fn write_lock_timeout_triggers_cleanup_and_closes_rx() {
    let s = build_setup(SHORT_WRITE_TIMEOUT, 8192, None);
    let (mut rx, _sw, ch) = (s.rx, s.server_w, Arc::new(s.channel));
    let held_guard = ch.writer.lock().await;
    let err = ch
        .send(&json!({"ping": 1}))
        .await
        .expect_err("lock timeout");
    assert!(err.to_string().contains("等待子进程输入管道锁超时") && ch.is_closed());
    assert_eq!(within(rx.recv(), "lock timeout rx").await, None);
    drop(held_guard);
    ch.shutdown().await;
    s.res.assert_all_released().await;
}

#[tokio::test]
async fn shutdown_is_idempotent_fails_pending_requests_and_interrupts_stalled_write() {
    let s = build_setup(WRITE_TIMEOUT, 8192, None);
    let _sw = s.server_w;
    let (rpc, mut inbound) = JsonRpcClient::new(s.channel, s.rx);
    let rpc = Arc::new(rpc);
    let pending = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move { rpc.call("session/prompt", json!({}), None).await }
    });
    let mut lines = BufReader::new(s.server_r).lines();
    let _ = next_json(&mut lines).await;
    let (entered_tx, entered_rx) = oneshot::channel();
    *s.stalled_tx.lock().expect("stalled_tx") = Some(entered_tx);
    *s.mode.lock().expect("stall") = WriteMode::StallAfterPartial;
    let stalled = tokio::spawn({
        let rpc = Arc::clone(&rpc);
        async move { rpc.notify("session/cancel", json!({})).await }
    });
    within(entered_rx, "entered stall").await.expect("entered");
    within(rpc.shutdown(), "shutdown").await;
    assert!(rpc.is_closed() && within(stalled, "stalled").await.expect("join").is_err());
    assert_rpc_failed_and_closed(pending, &mut inbound).await;
    s.res.assert_all_released().await;
    tokio::join!(rpc.shutdown(), rpc.shutdown());
    assert!(rpc.is_closed() && rpc.call("after/shutdown", json!({}), None).await.is_err());
}

#[tokio::test]
async fn write_failure_under_full_inbound_backpressure_does_not_deadlock() {
    let mut payload = String::new();
    for i in 0..=(INBOUND_CHANNEL_CAP + 4) {
        payload.push_str(&format!("{{\"seq\":{i}}}\n"));
    }
    let (full_tx, full_rx) = oneshot::channel();
    let s = build_setup(WRITE_TIMEOUT, 256, Some((payload.len(), full_tx)));
    let (mut rx, mut sw) = (s.rx, s.server_w);

    let feeder = tokio::spawn(async move {
        let _ = sw.write_all(payload.as_bytes()).await;
        let _ = sw.flush().await;
        sw
    });
    within(full_rx, "reader consumed past inbound cap")
        .await
        .expect("full_tx");

    *s.mode.lock().expect("set reset") = WriteMode::FailWrite(io::ErrorKind::ConnectionReset);
    let err = within(
        s.channel.send(&json!({"ping": 1})),
        "send under backpressure",
    )
    .await
    .expect_err("write error must fail");
    assert!(err.to_string().contains("写入子进程失败"));
    s.res.assert_all_released().await;
    let _ = feeder.await;

    let mut drained = 0usize;
    while within(rx.recv(), "rx drain").await.is_some() {
        drained += 1;
    }
    assert!(drained <= INBOUND_CHANNEL_CAP);
}

#[tokio::test]
async fn drop_channel_stops_background_tasks_and_stderr_survives_shutdown() {
    let s = build_setup(WRITE_TIMEOUT, 8192, None);
    let mut rx = s.rx;
    drop(s.channel);
    assert_eq!(within(rx.recv(), "drop closes rx").await, None);
    s.res.assert_all_released().await;

    let (mut err, pipe) = tokio::io::duplex(128);
    err.write_all(b"session not found").await.unwrap();
    drop(err);
    let (channel, mut rx) = NdjsonChannel::from_parts(
        Box::new(tokio::io::sink()),
        tokio::io::empty(),
        Some(pipe),
        None,
        WRITE_TIMEOUT,
    );
    channel.shutdown().await;
    assert!(within(rx.recv(), "等待读端结束").await.is_none());
    assert_eq!(channel.stderr_snapshot().await, "session not found");
}

#[tokio::test]
async fn external_cancel_mid_write_trips_circuit_breaker_and_drops_writer() {
    let s = build_setup(WRITE_TIMEOUT, 8192, None);
    let (_sw, mut rx) = (s.server_w, s.rx);
    let (entered_tx, entered_rx) = oneshot::channel();
    *s.stalled_tx.lock().expect("set stalled_tx") = Some(entered_tx);
    *s.mode.lock().expect("set stall") = WriteMode::StallAfterPartial;
    {
        let payload = json!({"partial": "frame"});
        let send_fut = s.channel.send(&payload);
        tokio::pin!(send_fut);
        tokio::select! {
            biased;
            res = &mut send_fut => panic!("预期写帧挂起，却提前返回: {res:?}"),
            entered = within(entered_rx, "半截写挂起") => entered.expect("entered_tx"),
        }
    }
    assert!(s.channel.is_closed() && s.channel.send(&json!({"next": 1})).await.is_err());
    assert_eq!(within(rx.recv(), "读端应随熔断关闭").await, None);
    s.res.assert_all_released().await;
}

#[tokio::test]
async fn missing_bin_maps_unavailable_and_oversized_line_records_stderr_cause() {
    let missing = Path::new("/nonexistent/meshagent-missing-cli-binary");
    let err = NdjsonChannel::spawn(missing, &[], &std::env::temp_dir(), &[]).err();
    assert!(
        matches!(err, Some(ProviderError::Unavailable(_))),
        "{err:?}"
    );

    let ((writer, _peer_r), (_peer_w, reader)) = (tokio::io::duplex(256), tokio::io::duplex(256));
    let (ch, _rx) = NdjsonChannel::from_streams(writer, reader);
    ch.begin_turn().await;
    assert!(ch.turn_children().await.is_none() && ch.turn_children().await.is_none());
    ch.shutdown().await;

    let ((w2, _r2), (mut peer_in, reader2)) =
        (tokio::io::duplex(256), tokio::io::duplex(64 * 1024));
    let (ch2, mut rx2) = NdjsonChannel::from_streams(w2, reader2);
    tokio::spawn(async move {
        let chunk = vec![b'a'; 64 * 1024];
        for _ in 0..((MAX_LINE_BYTES / chunk.len()) + 2) {
            if peer_in.write_all(&chunk).await.is_err() {
                break;
            }
        }
    });
    assert_eq!(within(rx2.recv(), "超长行断流").await, None);
    assert!(ch2.stderr_snapshot().await.contains("16 MiB"));
}
