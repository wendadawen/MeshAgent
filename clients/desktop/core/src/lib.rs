//! MeshAgent 桌面纯 Rust 核心（由 Electron 主进程拉起的本地 NDJSON Sidecar）。
//!
//! 职责单一：Hub 连接池与加密凭证存储、本地 `mesh-server` 托管与探活、安全外链/编辑器打开、
//! 流式下载落盘、HTML 预览存储、5 槽通知队列以及纯 Rust 流式 minisign 自动更新。

pub mod commands;
pub mod editor;
pub mod file_saves;
pub mod local_hub;
pub mod notify;
pub mod rpc;
pub mod updater;

use std::path::PathBuf;
use std::sync::Arc;

use mesh_connector::{
    BridgeEventDto, ConnectionProfile, FileHubStore, HtmlPreviewStore, HubClient, HubPool,
    run_event_forwarder,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::commands::{CoreConfig, DesktopState, HostEvent, HostEventSink};
use crate::file_saves::FileSaves;
use crate::local_hub::{LocalHub, LocalHubOptions};
use crate::notify::{DesktopNotifier, NotificationRelay};
use crate::rpc::{OutboundFrame, RpcRequest, dispatch};
use crate::updater::UpdaterManager;

/// 从环境变量读取 Electron 注入的运行时目录与应用元数据。
pub fn config_from_env() -> CoreConfig {
    let app_version = std::env::var("MESHAGENT_APP_VERSION")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());

    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);

    let app_data_dir = env_path("MESHAGENT_APP_DATA_DIR").unwrap_or_else(|| {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Application Support/dev.meshagent.desktop")
        }
        #[cfg(not(target_os = "macos"))]
        {
            home.join(".config/dev.meshagent.desktop")
        }
    });

    let app_cache_dir = env_path("MESHAGENT_APP_CACHE_DIR").unwrap_or_else(|| {
        #[cfg(target_os = "macos")]
        {
            home.join("Library/Caches/dev.meshagent.desktop")
        }
        #[cfg(not(target_os = "macos"))]
        {
            home.join(".cache/dev.meshagent.desktop")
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

    let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<OutboundFrame>();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<HostEvent>();
    let sink = HostEventSink::new(event_tx);

    let event_frame_tx = frame_tx.clone();
    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            if event_frame_tx.send(OutboundFrame::Event { event }).is_err() {
                break;
            }
        }
    });

    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(frame) = frame_rx.recv().await {
            let Ok(mut line) = serde_json::to_string(&frame) else {
                continue;
            };
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });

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
    });

    let forward_notifier = Arc::clone(&notifier);
    let forward_sink = sink.clone();
    tokio::spawn(run_event_forwarder(pool, hubs, move |event| {
        match &event {
            BridgeEventDto::Envelope { hub_id, envelope } => {
                forward_notifier.handle_events(hub_id, std::slice::from_ref(envelope));
            }
            BridgeEventDto::EnvelopeBatch { hub_id, envelopes } => {
                forward_notifier.handle_events(hub_id, envelopes);
            }
            _ => {}
        }
        forward_sink.emit_bridge(event);
    }));

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req = match serde_json::from_str::<RpcRequest>(trimmed) {
            Ok(req) => req,
            Err(err) => {
                tracing::warn!(error = %err, "忽略无法解析的桌面核心 RPC 行");
                continue;
            }
        };
        let state_ref = Arc::clone(&state);
        let tx_ref = frame_tx.clone();
        tokio::spawn(async move {
            let reply = dispatch(state_ref, req).await;
            let _ = tx_ref.send(reply);
        });
    }

    // 宿主关闭 stdin：清理未完成下载临时文件并等待输出刷尽。
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), file_saves.abort_all()).await;
    drop(frame_tx);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), writer_task).await;
}
