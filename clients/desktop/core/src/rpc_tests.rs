//! 桌面核心 RPC 窗口重置顺序屏障与 HTML 预览清理单元测试。

use super::*;
use crate::commands::{CoreConfig, HostEventSink};
use crate::file_saves::FileSaves;
use crate::local_hub::LocalHub;
use crate::notify::{DesktopNotifier, NotificationRelay};
use crate::updater::UpdaterManager;
use mesh_connector::notify::NotifyTargetKind;
use mesh_connector::{ConnectionProfile, FileHubStore, HtmlPreviewStore, HubClient, HubPool};
use tokio::sync::{mpsc, watch};

fn test_state(dir: &std::path::Path) -> Result<DesktopState, String> {
    let (tx, _rx) = mpsc::channel(64);
    let (closed_tx, _closed_rx) = watch::channel(false);
    let sink = HostEventSink::bounded(tx, closed_tx);
    let pool = Arc::new(HubPool::default_client(ConnectionProfile::Desktop));
    let hubs = Arc::new(FileHubStore::in_app_dir(dir));
    let notify = Arc::new(NotificationRelay::default());
    let notifier = DesktopNotifier::new(Arc::clone(&hubs), Arc::clone(&notify), sink.clone());
    let local_hub = Arc::new(LocalHub::new());
    let config = CoreConfig {
        app_version: "0.1.0".into(),
        app_data_dir: dir.join("data"),
        app_cache_dir: dir.join("cache"),
        downloads_dir: dir.join("downloads"),
        app_bundle_path: None,
    };
    let html_preview = Arc::new(HtmlPreviewStore::new());
    let updater = UpdaterManager::new(config.clone(), Arc::clone(&local_hub), sink.clone());
    Ok(DesktopState {
        config,
        client: HubClient::new(pool, Arc::clone(&hubs)),
        hubs,
        local_hub,
        notify,
        notifier,
        html_preview,
        file_saves: FileSaves::default(),
        updater,
        sink,
        window_guard: std::sync::Mutex::new(0),
    })
}

fn raw_params(val: serde_json::Value) -> Option<Box<RawValue>> {
    serde_json::value::to_raw_value(&val).ok()
}

#[tokio::test]
async fn window_reset_clears_html_preview_store() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let state = test_state(dir.path())?;
    let handle = state
        .html_preview
        .register("<h1>hi</h1>".into())
        .map_err(|e| e.to_string())?;
    let preview_path = format!("/{}", handle.id);
    assert_eq!(
        crate::commands::mesh_fetch_html_preview(&state, "GET", &preview_path).status,
        200
    );
    let reset_gen = begin_window_reset(&state);
    finish_window_reset(&state, reset_gen).await;
    assert_eq!(
        crate::commands::mesh_fetch_html_preview(&state, "GET", &preview_path).status,
        404
    );
    Ok(())
}

#[tokio::test]
async fn prepare_rpc_orders_window_reset_before_new_page_ready_and_preview() -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let state = test_state(dir.path())?;
    let old = state
        .html_preview
        .register("<p>old</p>".into())
        .map_err(|e| e.to_string())?;
    let _ = state.notify.take_pending();

    // 1. 旧页面重置到达：立即置 not-ready、清空旧预览并同步推进保存代际，仅异步收尾旧文件保存。
    let old_save_epoch = state.file_saves.current_generation();
    let old_token = state
        .file_saves
        .begin_save_in_dir_with_epoch(
            state.config.downloads_dir.clone(),
            "old.bin".into(),
            old_save_epoch,
        )
        .await
        .map_err(|e| e.to_string())?;
    let PreparedRpc::ResetFileSaves { id: 1, reset_gen } = prepare_rpc(
        &state,
        RpcRequest {
            id: 1,
            method: "mesh_window_reset".into(),
            params: None,
        },
    ) else {
        return Err("mesh_window_reset 应返回 ResetFileSaves".into());
    };
    assert_eq!(
        crate::commands::mesh_fetch_html_preview(&state, "GET", &format!("/{}", old.id)).status,
        404
    );
    let target = NotifyTarget {
        hub_id: "h1".into(),
        session_id: Some("s1".into()),
        turn_id: None,
        kind: NotifyTargetKind::Approval,
        request_id: Some("a1".into()),
    };
    assert!(state.notify.route(target.clone(), true).is_none());

    // 2. 新页面认领通知并就绪、注册新预览，并发起新保存任务。
    let PreparedRpc::BeginSave {
        req: save_req,
        save_epoch,
    } = prepare_rpc(
        &state,
        RpcRequest {
            id: 5,
            method: "mesh_begin_save_file".into(),
            params: raw_params(serde_json::json!({ "fileName": "new.bin" })),
        },
    )
    else {
        return Err("mesh_begin_save_file 应捕获当前保存代际".into());
    };
    let state_arc = Arc::new(state);
    let OutboundFrame::Response {
        ok: true,
        result: Some(new_token_val),
        ..
    } = dispatch_begin_save(Arc::clone(&state_arc), save_req, save_epoch).await
    else {
        return Err("新页面保存任务应创建成功".into());
    };
    let new_token: u64 = serde_json::from_str(new_token_val.get()).map_err(|e| e.to_string())?;
    let state = &state_arc;
    let PreparedRpc::Immediate(OutboundFrame::Response {
        ok: true,
        result: Some(pending_val),
        ..
    }) = prepare_rpc(
        state,
        RpcRequest {
            id: 2,
            method: "mesh_take_pending_notification".into(),
            params: None,
        },
    )
    else {
        return Err("take_pending 应立即成功返回".into());
    };
    assert_eq!(
        serde_json::from_str::<Option<NotifyTarget>>(pending_val.get())
            .map_err(|e| e.to_string())?,
        Some(target.clone())
    );
    let PreparedRpc::Immediate(OutboundFrame::Response {
        ok: true,
        result: Some(handle_val),
        ..
    }) = prepare_rpc(
        state,
        RpcRequest {
            id: 3,
            method: "mesh_register_html_preview".into(),
            params: raw_params(serde_json::json!({ "html": "<p>new</p>" })),
        },
    )
    else {
        return Err("register_html_preview 应立即成功返回".into());
    };
    let handle_json: serde_json::Value =
        serde_json::from_str(handle_val.get()).map_err(|e| e.to_string())?;
    let new_id = handle_json["id"]
        .as_str()
        .ok_or("missing preview id")?
        .to_owned();

    // 3. 即使旧重置的异步收尾晚于新页面就绪完成，也不得把 ready 打回 false、清空新预览或误杀新保存。
    finish_window_reset(state, reset_gen).await;
    assert!(state.notify.route(target, true).is_some());
    assert_eq!(
        crate::commands::mesh_fetch_html_preview(state, "GET", &format!("/{new_id}")).status,
        200
    );
    assert!(state.file_saves.finish_save(old_token).await.is_err());
    assert_eq!(
        state
            .file_saves
            .finish_save(new_token)
            .await
            .map_err(|e| e.to_string())?,
        "new.bin"
    );

    // 4. 预览注销同样按序立即生效。
    assert!(matches!(
        prepare_rpc(
            state,
            RpcRequest {
                id: 4,
                method: "mesh_revoke_html_preview".into(),
                params: raw_params(serde_json::json!({ "id": new_id })),
            },
        ),
        PreparedRpc::Immediate(OutboundFrame::Response { ok: true, .. })
    ));
    assert_eq!(
        crate::commands::mesh_fetch_html_preview(state, "GET", &format!("/{new_id}")).status,
        404
    );
    Ok(())
}
