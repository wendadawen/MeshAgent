//! 桌面端与移动端 Tauri 原生壳共享的极薄指令宏与预览响应适配器（单文件复用，无空壳 crate）。

use mesh_connector::{HtmlPreviewStore, build_http_preview_response};

/// 双端原生壳共用的 Hub 连接与通知状态契约。
pub trait HubShellState: Send + Sync + 'static {
    fn client(&self) -> &mesh_connector::HubClient;
    fn default_device_name() -> String;
    fn before_remove_hub(&self, hub_id: &str);
    fn after_remove_hub(&self, hub_id: &str);
    fn observe_reply(&self, _hub_id: &str, _reply: &mesh_protocol::Reply) {}
    fn dismiss_session_notifications(&self, hub_id: &str, session_id: &str);
    fn take_pending_notification(&self) -> Option<mesh_connector::notify::NotifyTarget>;
}

/// 初始化客户端原生壳日志订阅器（遵循 `RUST_LOG`，默认 `info`）。
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();
}

/// 返回客户端更新包磁盘缓存目录（复用 `mesh_updater::UPDATES_CACHE_DIR` 单一真源）。
pub fn update_cache_dir(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager;
    app.path()
        .app_cache_dir()
        .ok()
        .map(|dir| dir.join(mesh_updater::UPDATES_CACHE_DIR))
}

/// 将共享 `mesh_connector::build_http_preview_response` 结果映射为 Tauri HTTP 响应。
pub fn build_html_preview_response(
    store: &HtmlPreviewStore,
    request: &tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    use tauri::http::{Response, StatusCode, header};

    let res = build_http_preview_response(store, request.method().as_str(), request.uri().path());
    let status = StatusCode::from_u16(res.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, res.content_type);
    if let Some(csp) = res.csp {
        builder = builder.header(header::CONTENT_SECURITY_POLICY, csp);
    }
    if let Some(cache) = res.cache_control {
        builder = builder.header(header::CACHE_CONTROL, cache);
    }
    if let Some(nosniff) = res.x_content_type_options {
        builder = builder.header(header::X_CONTENT_TYPE_OPTIONS, nosniff);
    }
    builder
        .body(res.body)
        .unwrap_or_else(|_| Response::new(Vec::new()))
}

/// 向桥接事件通道推送最新更新状态并返回规范化快照。
pub fn publish_update_state<T>(
    app: &tauri::AppHandle,
    state: &mesh_updater::UpdaterCore<T>,
    next: mesh_updater::UpdateStateDto,
) -> mesh_updater::UpdateStateDto {
    state.publish(next, |event| {
        let _ = tauri::Emitter::emit(app, mesh_connector::BRIDGE_EVENT_NAME, event);
    })
}

/// 在调用模块生成双端同名的 Hub 连接与 HTML 预览 Tauri 指令。
macro_rules! define_shared_hub_commands {
    ($state:ty) => {
        #[tauri::command]
        pub async fn mesh_list_hubs(
            state: tauri::State<'_, $state>,
        ) -> Result<Vec<mesh_connector::HubEntry>, mesh_protocol::ErrorPayload> {
            <$state as crate::tauri_shared::HubShellState>::client(&state)
                .list_hubs()
                .await
        }

        #[tauri::command]
        pub async fn mesh_pair_hub(
            state: tauri::State<'_, $state>,
            code: String,
            device_name: Option<String>,
        ) -> Result<mesh_connector::HubEntry, mesh_protocol::ErrorPayload> {
            <$state as crate::tauri_shared::HubShellState>::client(&state)
                .pair_hub(
                    &code,
                    device_name.as_deref(),
                    <$state as crate::tauri_shared::HubShellState>::default_device_name,
                )
                .await
        }

        #[tauri::command]
        pub async fn mesh_remove_hub(
            state: tauri::State<'_, $state>,
            hub_id: String,
        ) -> Result<(), mesh_protocol::ErrorPayload> {
            <$state as crate::tauri_shared::HubShellState>::before_remove_hub(&state, &hub_id);
            let result = <$state as crate::tauri_shared::HubShellState>::client(&state)
                .remove_hub(&hub_id)
                .await;
            <$state as crate::tauri_shared::HubShellState>::after_remove_hub(&state, &hub_id);
            result
        }

        #[tauri::command]
        pub async fn mesh_update_hub_network(
            state: tauri::State<'_, $state>,
            hub_id: String,
            patch: mesh_connector::HubNetworkPatch,
        ) -> Result<mesh_connector::HubEntry, mesh_protocol::ErrorPayload> {
            <$state as crate::tauri_shared::HubShellState>::client(&state)
                .update_hub_network(&hub_id, patch)
                .await
        }

        #[tauri::command]
        pub async fn mesh_connect(
            state: tauri::State<'_, $state>,
            hub_id: String,
        ) -> Result<(), mesh_protocol::ErrorPayload> {
            <$state as crate::tauri_shared::HubShellState>::client(&state)
                .connect(&hub_id)
                .await
        }

        #[tauri::command]
        pub async fn mesh_disconnect(
            state: tauri::State<'_, $state>,
            hub_id: String,
        ) -> Result<(), mesh_protocol::ErrorPayload> {
            <$state as crate::tauri_shared::HubShellState>::client(&state)
                .disconnect(&hub_id)
                .await
        }

        #[tauri::command]
        pub async fn mesh_hub_state(
            state: tauri::State<'_, $state>,
            hub_id: String,
        ) -> Result<mesh_connector::ConnectionState, mesh_protocol::ErrorPayload> {
            Ok(
                <$state as crate::tauri_shared::HubShellState>::client(&state)
                    .hub_state(&hub_id)
                    .await,
            )
        }

        #[tauri::command]
        pub async fn mesh_send_command(
            state: tauri::State<'_, $state>,
            hub_id: String,
            command: mesh_protocol::Command,
        ) -> Result<mesh_protocol::Reply, mesh_protocol::ErrorPayload> {
            let reply = <$state as crate::tauri_shared::HubShellState>::client(&state)
                .send_command(&hub_id, command)
                .await?;
            <$state as crate::tauri_shared::HubShellState>::observe_reply(&state, &hub_id, &reply);
            Ok(reply)
        }

        /// 打开或聚焦指定会话时撤回该会话留在系统通知中心的提醒卡片。
        #[tauri::command]
        pub fn mesh_dismiss_session_notifications(
            state: tauri::State<'_, $state>,
            hub_id: String,
            session_id: String,
        ) {
            <$state as crate::tauri_shared::HubShellState>::dismiss_session_notifications(
                &state,
                &hub_id,
                &session_id,
            );
        }

        #[tauri::command]
        pub fn mesh_take_pending_notification(
            state: tauri::State<'_, $state>,
        ) -> Option<mesh_connector::notify::NotifyTarget> {
            <$state as crate::tauri_shared::HubShellState>::take_pending_notification(&state)
        }

        /// 登记本地 HTML 预览文档并返回隔离协议 URL（与主窗口严格 CSP 解耦，允许单文件 HTML 内联脚本）。
        #[tauri::command]
        pub fn mesh_register_html_preview(
            state: tauri::State<'_, std::sync::Arc<mesh_connector::HtmlPreviewStore>>,
            html: String,
        ) -> Result<mesh_connector::HtmlPreviewHandle, mesh_protocol::ErrorPayload> {
            state.register(html).map_err(|detail| {
                mesh_protocol::ErrorPayload::new(mesh_protocol::ErrorCode::InvalidInput, detail)
            })
        }

        /// 注销不再使用的本地 HTML 预览文档，释放内存。
        #[tauri::command]
        pub fn mesh_revoke_html_preview(
            state: tauri::State<'_, std::sync::Arc<mesh_connector::HtmlPreviewStore>>,
            id: String,
        ) {
            state.revoke(&id);
        }
    };
}

/// 在调用模块生成双端同名的更新状态与配置读写 Tauri 指令。
macro_rules! define_shared_updater_commands {
    ($state:ty) => {
        #[tauri::command]
        pub fn mesh_update_state(
            app: tauri::AppHandle,
            state: tauri::State<'_, $state>,
        ) -> mesh_updater::UpdateStateDto {
            state.snapshot(&app.package_info().version.to_string())
        }

        #[tauri::command]
        pub async fn mesh_update_config(app: tauri::AppHandle) -> mesh_updater::UpdaterConfigDto {
            use tauri::Manager;
            let dir = app.path().app_data_dir().ok();
            mesh_updater::read_config_dto(dir.as_deref()).await
        }

        #[tauri::command]
        pub async fn mesh_set_update_config(
            app: tauri::AppHandle,
            input: mesh_updater::SetUpdateConfigInput,
        ) -> Result<mesh_updater::UpdaterConfigDto, mesh_protocol::ErrorPayload> {
            use tauri::Manager;
            let dir = app.path().app_data_dir().ok();
            mesh_updater::apply_config_in_dir(dir.as_deref(), input)
                .await
                .map_err(|err| {
                    err.into_coded(
                        mesh_protocol::ErrorCode::InvalidInput,
                        mesh_protocol::ErrorCode::Storage,
                        mesh_protocol::ErrorPayload::new,
                    )
                })
        }
    };
}

pub(crate) use {define_shared_hub_commands, define_shared_updater_commands};
