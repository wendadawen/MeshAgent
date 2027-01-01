//! MeshAgent 桌面纯 Rust 核心（由 Electron 主进程拉起的本地 NDJSON Sidecar）。
//!
//! 职责单一：Hub 连接池与加密凭证存储、本地 `mesh-server` 托管与探活、安全外链/编辑器打开、
//! 流式下载落盘、HTML 预览存储、5 槽通知队列以及纯 Rust 流式 minisign 自动更新。

pub mod commands;
pub mod editor;
pub mod file_saves;
pub mod local_hub;
pub mod local_pair;
pub mod notify;
pub mod rpc;
pub mod updater;

use std::path::PathBuf;
use std::sync::Arc;

use mesh_connector::{
    BridgeEventDto, ConnectionProfile, FileHubStore, HtmlPreviewStore, HubClient, HubPool,
    run_event_forwarder,
};
use tokio::sync::{mpsc, oneshot, watch};

use crate::commands::{CoreConfig, DesktopState, HostEvent, HostEventSink};
use crate::file_saves::FileSaves;
use crate::local_hub::{LocalHub, LocalHubOptions};
use crate::notify::{DesktopNotifier, NotificationRelay};
use crate::rpc::{
    OutboundFrame, PreparedRpc, RpcRequest, dispatch, dispatch_begin_save, finish_window_reset,
    prepare_rpc,
};
use crate::updater::UpdaterManager;

/// 从环境变量读取 Electron 注入的运行时目录与应用元数据。
pub fn config_from_env() -> CoreConfig {
    let app_version = std::env::var("MESHAGENT_APP_VERSION")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("MESHAGENT_BUILD_VERSION").to_owned());

    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);

    let app_data_dir = env_path("MESHAGENT_APP_DATA_DIR").unwrap_or_else(|| {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Application Support/MeshAgent")
        }
        #[cfg(not(target_os = "macos"))]
        {
            home.join(".config/MeshAgent")
        }
    });

    let app_cache_dir = env_path("MESHAGENT_APP_CACHE_DIR").unwrap_or_else(|| {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Caches/MeshAgent")
        }
        #[cfg(not(target_os = "macos"))]
        {
            home.join(".cache/MeshAgent")
        }
    });

    let downloads_dir =
        env_path("MESHAGENT_DOWNLOADS_DIR").unwrap_or_else(|| home.join("Downloads"));
    let app_bundle_path = env_path("MESHAGENT_APP_BUNDLE_PATH");

    CoreConfig {
        app_version,
        app_data_dir,
        app_cache_dir,
        downloads_dir,
        app_bundle_path,
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

/// 组装核心状态并运行 NDJSON stdio 事件循环，stdin 关闭（宿主退出）时优雅清理并退出。
pub async fn run_stdio_server(config: CoreConfig) {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel::<WriterMsg>(FRAME_CHANNEL_CAPACITY);
    let (writer_closed_tx, writer_closed_rx) = watch::channel(false);
    let (event_tx, mut event_rx) = mpsc::channel::<HostEvent>(EVENT_CHANNEL_CAPACITY);
    let sink = HostEventSink::bounded(event_tx, writer_closed_tx.clone());

    let (drain_tx, drain_rx) = watch::channel(false);
    let mut event_drain_rx = drain_rx;
    let event_frame_tx = frame_tx.clone();
    let event_closed_tx = writer_closed_tx.clone();
    let event_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                changed = event_drain_rx.changed() => {
                    if changed.is_err() || *event_drain_rx.borrow() {
                        break;
                    }
                }
                maybe_event = event_rx.recv() => {
                    let Some(event) = maybe_event else {
                        break;
                    };
                    if !try_send_frame(
                        &event_frame_tx,
                        WriterMsg::Frame(OutboundFrame::Event { event }),
                        &event_closed_tx,
                    ) {
                        break;
                    }
                }
            }
        }
    });

    let writer_done = spawn_writer_thread(std::io::stdout(), frame_rx, writer_closed_tx.clone());

    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let hubs = Arc::new(FileHubStore::in_app_dir(&config.app_data_dir));
    let notify = Arc::new(NotificationRelay::default());
    let notifier = DesktopNotifier::new(Arc::clone(&hubs), Arc::clone(&notify), sink.clone());
    let local_hub = Arc::new(LocalHub::with_options(LocalHubOptions {
        app_version: Some(config.app_version.clone()),
        ..Default::default()
    }));
    let html_preview = Arc::new(HtmlPreviewStore::new());
    let file_saves = FileSaves::default();
    file_saves.spawn_cleanup_stale_parts(config.downloads_dir.clone());
    let updater = UpdaterManager::new(config.clone(), Arc::clone(&local_hub), sink.clone());

    let state = Arc::new(DesktopState {
        config,
        client: HubClient::new(Arc::clone(&pool), Arc::clone(&hubs)),
        hubs: Arc::clone(&hubs),
        local_hub,
        notify,
        notifier: Arc::clone(&notifier),
        html_preview,
        file_saves: file_saves.clone(),
        updater,
        sink: sink.clone(),
        window_guard: std::sync::Mutex::new(0),
    });

    let forward_notifier = Arc::clone(&notifier);
    let forward_sink = sink.clone();
    let forward_pool = Arc::clone(&pool);
    tokio::spawn(run_event_forwarder(pool, hubs, move |event| {
        match &event {
            BridgeEventDto::Envelope { hub_id, envelope } => {
                forward_notifier.handle_events(hub_id, std::slice::from_ref(envelope));
            }
            BridgeEventDto::EnvelopeBatch { hub_id, envelopes } => {
                forward_notifier.handle_events(hub_id, envelopes);
            }
            BridgeEventDto::StreamLagged { hub_id, latest_seq } => {
                forward_notifier.handle_stream_lagged(
                    hub_id.as_deref(),
                    *latest_seq,
                    Arc::clone(&forward_pool),
                );
            }
            _ => {}
        }
        forward_sink.emit_bridge(event);
    }));

    let state_loop = Arc::clone(&state);
    let tx_loop = frame_tx.clone();
    let closed_loop = writer_closed_tx.clone();
    let (line_rx, recycle_tx) = spawn_stdin_reader_thread();
    run_stdin_loop(line_rx, writer_closed_rx, move |line| {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            match serde_json::from_str::<RpcRequest>(trimmed) {
                Ok(req) => match prepare_rpc(&state_loop, req) {
                    PreparedRpc::Immediate(reply) => {
                        let _ = try_send_frame(&tx_loop, WriterMsg::Frame(reply), &closed_loop);
                    }
                    PreparedRpc::ResetFileSaves { id, reset_gen } => {
                        let state_ref = Arc::clone(&state_loop);
                        let tx_ref = tx_loop.clone();
                        let closed_ref = closed_loop.clone();
                        tokio::spawn(async move {
                            finish_window_reset(&state_ref, reset_gen).await;
                            let _ = try_send_frame(
                                &tx_ref,
                                WriterMsg::Frame(OutboundFrame::ok_null(id)),
                                &closed_ref,
                            );
                        });
                    }
                    PreparedRpc::BeginSave { req, save_epoch } => {
                        let state_ref = Arc::clone(&state_loop);
                        let tx_ref = tx_loop.clone();
                        let closed_ref = closed_loop.clone();
                        tokio::spawn(async move {
                            let reply = dispatch_begin_save(state_ref, req, save_epoch).await;
                            let _ = try_send_frame(&tx_ref, WriterMsg::Frame(reply), &closed_ref);
                        });
                    }
                    PreparedRpc::Spawn(req) => {
                        let state_ref = Arc::clone(&state_loop);
                        let tx_ref = tx_loop.clone();
                        let closed_ref = closed_loop.clone();
                        tokio::spawn(async move {
                            let reply = dispatch(state_ref, req).await;
                            let _ = try_send_frame(&tx_ref, WriterMsg::Frame(reply), &closed_ref);
                        });
                    }
                },
                Err(err) => {
                    tracing::warn!(error = %err, "忽略无法解析的桌面核心 RPC 行");
                }
            }
        }
        if line.capacity() <= STDIN_BUF_MAX_RETAIN {
            let _ = recycle_tx.try_send(line);
        }
    })
    .await;

    // 宿主关闭 stdin 或写管道断开/满载：先停止并等待事件转发收敛，再非阻塞投递 Drain（总预算 <= 2.5s < 3.1s）。
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(1500),
        file_saves.abort_all(),
    )
    .await;
    drop(state);
    drop(notifier);
    drop(sink);
    let _ = drain_tx.send(true);
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), event_task).await;
    let drained_sent = frame_tx.try_send(WriterMsg::Drain).is_ok();
    drop(frame_tx);
    if drained_sent {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), writer_done).await;
    }
}

const EVENT_CHANNEL_CAPACITY: usize = 1024;
const FRAME_CHANNEL_CAPACITY: usize = 1024;
const STDOUT_BUF_CAPACITY: usize = 64 * 1024;
const STDIN_BUF_MAX_RETAIN: usize = 1024 * 1024;
const WRITER_LINE_MAX_RETAIN: usize = 64 * 1024;

enum WriterMsg {
    Frame(OutboundFrame),
    Drain,
}

/// 异步上下文严禁调用会阻塞 OS 线程的 `SyncSender::send`；通道满或断开时立即触发关闭防 OOM 与死锁。
fn try_send_frame(
    tx: &std::sync::mpsc::SyncSender<WriterMsg>,
    msg: WriterMsg,
    closed_tx: &watch::Sender<bool>,
) -> bool {
    match tx.try_send(msg) {
        Ok(()) => true,
        Err(std::sync::mpsc::TrySendError::Full(_)) => {
            tracing::warn!("stdout 有界写通道已满，触发背压关闭主循环防 OOM");
            let _ = closed_tx.send(true);
            false
        }
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
            let _ = closed_tx.send(true);
            false
        }
    }
}

/// 独立 detached 线程读取 `stdin` 并复用行缓冲区，避免大载荷（512KB 文件分片）反复丢弃重分配。
fn spawn_stdin_reader_thread() -> (mpsc::Receiver<String>, std::sync::mpsc::SyncSender<String>) {
    let (line_tx, line_rx) = mpsc::channel::<String>(64);
    let (recycle_tx, recycle_rx) = std::sync::mpsc::sync_channel::<String>(8);
    let _ = std::thread::Builder::new()
        .name("mesh-desktop-stdin".into())
        .spawn(move || {
            use std::io::BufRead as _;
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            loop {
                let mut line = recycle_rx.try_recv().unwrap_or_default();
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if line_tx.blocking_send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    (line_rx, recycle_tx)
}

fn write_frame_buffered<W: std::io::Write>(
    writer: &mut W,
    line_buf: &mut Vec<u8>,
    frame: &OutboundFrame,
) -> bool {
    line_buf.clear();
    if serde_json::to_writer(&mut *line_buf, frame).is_err() {
        return true;
    }
    line_buf.push(b'\n');
    let ok = writer.write_all(line_buf).is_ok();
    if line_buf.capacity() > WRITER_LINE_MAX_RETAIN {
        line_buf.clear();
        line_buf.shrink_to(WRITER_LINE_MAX_RETAIN);
    }
    ok
}

/// 独立 detached 线程写入 `stdout`：`BufWriter` 批量 `try_recv` 后统一 `flush()`，大幅降低高频事件 syscall 次数。
fn spawn_writer_thread<W: std::io::Write + Send + 'static>(
    writer: W,
    frame_rx: std::sync::mpsc::Receiver<WriterMsg>,
    closed_tx: watch::Sender<bool>,
) -> oneshot::Receiver<()> {
    let (done_tx, done_rx) = oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("mesh-desktop-stdout".into())
        .spawn(move || {
            use std::io::Write as _;
            let mut buf_writer = std::io::BufWriter::with_capacity(STDOUT_BUF_CAPACITY, writer);
            let mut line_buf = Vec::with_capacity(4096);
            let mut broken = false;
            let mut draining = false;
            while let Ok(msg) = frame_rx.recv() {
                match msg {
                    WriterMsg::Frame(frame) => {
                        if !write_frame_buffered(&mut buf_writer, &mut line_buf, &frame) {
                            broken = true;
                            break;
                        }
                    }
                    WriterMsg::Drain => break,
                }
                while let Ok(next) = frame_rx.try_recv() {
                    match next {
                        WriterMsg::Frame(frame) => {
                            if !write_frame_buffered(&mut buf_writer, &mut line_buf, &frame) {
                                broken = true;
                                break;
                            }
                        }
                        WriterMsg::Drain => {
                            draining = true;
                            break;
                        }
                    }
                }
                if broken || buf_writer.flush().is_err() {
                    broken = true;
                    break;
                }
                if draining {
                    break;
                }
            }
            if !broken {
                while let Ok(WriterMsg::Frame(frame)) = frame_rx.try_recv() {
                    if !write_frame_buffered(&mut buf_writer, &mut line_buf, &frame) {
                        broken = true;
                        break;
                    }
                }
                if !broken {
                    let _ = buf_writer.flush();
                }
            }
            let _ = closed_tx.send(true);
            let _ = done_tx.send(());
        });
    done_rx
}

async fn run_stdin_loop(
    mut line_rx: mpsc::Receiver<String>,
    mut writer_closed_rx: watch::Receiver<bool>,
    mut on_line: impl FnMut(String),
) {
    loop {
        if *writer_closed_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = writer_closed_rx.changed() => {
                if changed.is_err() || *writer_closed_rx.borrow() {
                    break;
                }
            }
            maybe_line = line_rx.recv() => match maybe_line {
                Some(line) => on_line(line),
                None => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct BrokenWriter;
    impl std::io::Write for BrokenWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        }
    }

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Ok(mut guard) = self.0.lock() {
                guard.extend_from_slice(buf);
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct GatedWriter(std::sync::mpsc::Receiver<()>);
    impl std::io::Write for GatedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn writer_exit_terminates_stdin_loop_even_when_stdin_stays_open() -> Result<(), String> {
        let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel(4);
        let (closed_tx, closed_rx) = watch::channel(false);
        let (_line_tx, line_rx) = mpsc::channel::<String>(4);

        let writer_done = spawn_writer_thread(BrokenWriter, frame_rx, closed_tx);
        let stdin_task = tokio::spawn(run_stdin_loop(line_rx, closed_rx, |_| {}));
        frame_tx
            .try_send(WriterMsg::Frame(OutboundFrame::ok_null(1)))
            .map_err(|e| e.to_string())?;

        tokio::time::timeout(std::time::Duration::from_secs(2), writer_done)
            .await
            .map_err(|_| "writer 线程未在写管道断开后退出")?
            .map_err(|e| e.to_string())?;
        tokio::time::timeout(std::time::Duration::from_secs(2), stdin_task)
            .await
            .map_err(|_| "stdin 读取循环未在写线程退出后同步终止")?
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[tokio::test]
    async fn drain_signal_flushes_and_exits_writer_even_with_live_tx_clone() -> Result<(), String> {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel(4);
        let _live_clone = frame_tx.clone();
        let (closed_tx, closed_rx) = watch::channel(false);
        let (line_tx, line_rx) = mpsc::channel::<String>(4);

        let writer_done = spawn_writer_thread(SharedWriter(Arc::clone(&buf)), frame_rx, closed_tx);
        let stdin_task = tokio::spawn(run_stdin_loop(line_rx, closed_rx, |_| {}));
        frame_tx
            .try_send(WriterMsg::Frame(OutboundFrame::ok_null(7)))
            .map_err(|e| e.to_string())?;
        frame_tx
            .try_send(WriterMsg::Drain)
            .map_err(|e| e.to_string())?;
        drop(line_tx);
        tokio::time::timeout(std::time::Duration::from_secs(2), stdin_task)
            .await
            .map_err(|_| "stdin EOF 未结束循环")?
            .map_err(|e| e.to_string())?;
        drop(frame_tx);
        tokio::time::timeout(std::time::Duration::from_millis(500), writer_done)
            .await
            .map_err(|_| "收到 Drain 消息后写线程未立即排空退出")?
            .map_err(|e| e.to_string())?;
        let out = String::from_utf8_lossy(&buf.lock().map_err(|_| "lock")?.clone()).into_owned();
        assert!(out.contains(r#""id":7"#), "排空退出前应刷出已入队帧: {out}");
        Ok(())
    }

    #[tokio::test]
    async fn full_bounded_channels_apply_backpressure_without_blocking() -> Result<(), String> {
        let (event_tx, mut event_rx) = mpsc::channel(1);
        let (event_closed_tx, event_closed_rx) = watch::channel(false);
        let sink = HostEventSink::bounded(event_tx, event_closed_tx);
        sink.send(HostEvent::NotifyDismiss {
            ids: vec!["1".into()],
        });
        assert!(!*event_closed_rx.borrow());
        sink.send(HostEvent::NotifyDismiss {
            ids: vec!["2".into()],
        });
        assert!(
            *event_closed_rx.borrow(),
            "event_tx 满载必须置位 closed_tx 触发重连自愈"
        );
        assert!(event_rx.recv().await.is_some());
        assert!(event_rx.try_recv().is_err());

        let (frame_tx, _frame_rx) = std::sync::mpsc::sync_channel(2);
        let (closed_tx, closed_rx) = watch::channel(false);
        let (_line_tx, line_rx) = mpsc::channel::<String>(4);
        let stdin_task = tokio::spawn(run_stdin_loop(line_rx, closed_rx.clone(), |_| {}));
        assert!(try_send_frame(
            &frame_tx,
            WriterMsg::Frame(OutboundFrame::ok_null(1)),
            &closed_tx
        ));
        assert!(try_send_frame(
            &frame_tx,
            WriterMsg::Frame(OutboundFrame::ok_null(2)),
            &closed_tx
        ));
        assert!(!*closed_rx.borrow());
        // 满载第 3 帧立即返回 false 并触发关闭信号，绝不阻塞 worker。
        assert!(!try_send_frame(
            &frame_tx,
            WriterMsg::Frame(OutboundFrame::ok_null(3)),
            &closed_tx
        ));
        assert!(*closed_rx.borrow());
        tokio::time::timeout(std::time::Duration::from_millis(500), stdin_task)
            .await
            .map_err(|_| "满通道背压未唤醒终止 stdin 循环")?
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[test]
    fn blocked_writer_thread_does_not_hang_runtime_drop() -> Result<(), String> {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(async move {
            let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel(4);
            let (closed_tx, _closed_rx) = watch::channel(false);
            let writer_done = spawn_writer_thread(GatedWriter(release_rx), frame_rx, closed_tx);
            let _ = frame_tx.try_send(WriterMsg::Frame(OutboundFrame::ok_null(9)));
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), writer_done)
                    .await
                    .is_err()
            );
        });
        drop(rt);
        let _ = release_tx.send(());
        Ok(())
    }
}
