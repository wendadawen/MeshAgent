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

fn is_valid_preview_host_for_scheme(scheme: &str, host: &str) -> bool {
    if scheme.eq_ignore_ascii_case(mesh_connector::HTML_PREVIEW_SCHEME) {
        host.eq_ignore_ascii_case("localhost")
    } else if scheme.eq_ignore_ascii_case("http") {
        let prefix_len = mesh_connector::HTML_PREVIEW_SCHEME.len();
        host.len() == prefix_len + ".localhost".len()
            && host
                .get(..prefix_len)
                .is_some_and(|p| p.eq_ignore_ascii_case(mesh_connector::HTML_PREVIEW_SCHEME))
            && host
                .get(prefix_len..)
                .is_some_and(|s| s.eq_ignore_ascii_case(".localhost"))
    } else {
        false
    }
}

/// 校验 `meshpreview://` 协议请求的源（scheme/host/port/userinfo）、`Host` 头与单段根路径 `/<id>`。
fn is_valid_preview_request_uri(
    uri: &tauri::http::Uri,
    host_header: Option<&tauri::http::HeaderValue>,
) -> bool {
    let Some(id_seg) = uri.path().strip_prefix('/') else {
        return false;
    };
    if id_seg.is_empty() || id_seg.contains('/') {
        return false;
    }
    let valid_host_header = match host_header {
        None => true,
        Some(value) => value.to_str().is_ok_and(|raw| {
            !raw.contains('@')
                && !raw.contains(':')
                && match uri.scheme_str() {
                    Some(scheme) => is_valid_preview_host_for_scheme(scheme, raw),
                    None => {
                        is_valid_preview_host_for_scheme(mesh_connector::HTML_PREVIEW_SCHEME, raw)
                            || is_valid_preview_host_for_scheme("http", raw)
                    }
                }
        }),
    };
    if !valid_host_header {
        return false;
    }
    match (uri.scheme_str(), uri.authority()) {
        (Some(scheme), Some(auth)) => {
            let auth_str = auth.as_str();
            !auth_str.contains('@')
                && !auth_str.contains(':')
                && auth.port_u16().is_none()
                && is_valid_preview_host_for_scheme(scheme, auth.host())
        }
        (None, None) => true,
        _ => false,
    }
}

/// 将共享 `mesh_connector::build_http_preview_response` 结果映射为 Tauri HTTP 响应。
pub fn build_html_preview_response(
    store: &HtmlPreviewStore,
    request: &tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    use tauri::http::{Response, StatusCode, header};

    let mut hosts = request.headers().get_all(header::HOST).iter();
    let ok = match (hosts.next(), hosts.next()) {
        (None, None) => is_valid_preview_request_uri(request.uri(), None),
        (Some(h), None) => is_valid_preview_request_uri(request.uri(), Some(h)),
        _ => false, // 拒绝任何重复 Host 头（防双 Host 头绕过）。
    };
    let target = if ok { request.uri().path() } else { "" };
    let res = build_http_preview_response(store, request.method().as_str(), target);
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

/// 返回当前客户端应用版本号字符串。
pub fn app_version(app: &tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

/// 手动更新检查/安装等待操作锁释放的有界超时（桌面端与移动端统一）。
pub const MANUAL_UPDATE_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 手动检查或安装等待操作锁超时时返回的明确忙态错误（绝不静默吞掉用户点击）。
pub fn updater_busy_error() -> mesh_protocol::ErrorPayload {
    mesh_protocol::ErrorPayload::new(
        mesh_protocol::ErrorCode::RateLimited,
        "正在执行其他更新操作，请稍候重试",
    )
}

/// 读取应用数据目录中的更新配置（目录或文件缺失时回落默认值）。
pub async fn load_update_config(app: &tauri::AppHandle) -> mesh_updater::UpdaterConfig {
    use tauri::Manager;
    let dir = app.path().app_data_dir().ok();
    mesh_updater::load_config_in_dir(dir.as_deref()).await
}

/// 校验并持久化更新配置，映射为统一协议错误载荷。
pub async fn apply_update_config(
    app: &tauri::AppHandle,
    input: mesh_updater::SetUpdateConfigInput,
) -> Result<mesh_updater::UpdaterConfig, mesh_protocol::ErrorPayload> {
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

/// 校验单个 URL 是否属于本应用源、受控预览源或开发态本机服务（严格拒绝凭据与非默认端口）。
fn is_allowed_origin(url: &tauri::Url, allow_dev_localhost: bool) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let scheme = url.scheme();
    let host = url.host_str();
    let is_app_origin = url.port().is_none()
        && ((scheme == "tauri" && host == Some("localhost"))
            || (matches!(scheme, "http" | "https") && host == Some("tauri.localhost")));
    let is_preview_origin = url.port().is_none()
        && ((scheme == mesh_connector::HTML_PREVIEW_SCHEME && host == Some("localhost"))
            || (scheme == "http"
                && host.and_then(|h| h.strip_suffix(".localhost"))
                    == Some(mesh_connector::HTML_PREVIEW_SCHEME)));
    let is_dev_origin = allow_dev_localhost
        && scheme == "http"
        && url.port() == Some(1420)
        && matches!(host, Some("localhost" | "127.0.0.1"));
    is_app_origin || is_preview_origin || is_dev_origin
}

/// 校验主窗口与受控预览帧的导航目标是否属于本应用源，阻止任意外链（如内联 SVG `<a>`）劫持主窗口跳离应用。
pub fn is_allowed_webview_navigation(url: &tauri::Url, allow_dev_localhost: bool) -> bool {
    if url.as_str() == "about:blank" {
        return true;
    }
    if url.scheme() == "blob" {
        if !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        let Ok(inner) = tauri::Url::parse(url.path()) else {
            return false;
        };
        if inner.scheme() == "blob" {
            return false;
        }
        return is_allowed_origin(&inner, allow_dev_localhost);
    }
    is_allowed_origin(url, allow_dev_localhost)
}

/// 按当前构建模式校验主窗口导航目标（仅开发态放行 `http://localhost:*`）。
pub fn is_allowed_main_navigation(url: &tauri::Url) -> bool {
    is_allowed_webview_navigation(url, cfg!(dev))
}

/// 注册全局 WebView 导航守卫插件：覆盖启动期按配置创建的主窗口与后续重建窗口。
pub fn navigation_guard_plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("mesh-nav-guard")
        .on_navigation(|webview, url| {
            let allowed = is_allowed_main_navigation(url);
            if !allowed {
                tracing::warn!(
                    label = webview.label(),
                    url = %url,
                    "已拦截跳离本应用源的主窗口导航请求"
                );
            }
            allowed
        })
        .build()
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

/// 向桥接事件通道推送更新错误状态并返回构造好的协议错误载荷。
pub fn publish_update_error<T>(
    app: &tauri::AppHandle,
    state: &mesh_updater::UpdaterCore<T>,
    current: String,
    code: mesh_protocol::ErrorCode,
    message: String,
) -> mesh_protocol::ErrorPayload {
    let message = state.publish_error(current, message, |event| {
        let _ = tauri::Emitter::emit(app, mesh_connector::BRIDGE_EVENT_NAME, event);
    });
    mesh_protocol::ErrorPayload::new(code, message)
}

/// 向前端转发已校验的通知点击事件；若 `emit` 失败则回存单槽供下次重载认领。
pub fn emit_notification_click(
    app: &tauri::AppHandle,
    target: mesh_connector::notify::NotifyTarget,
    on_emit_failed: impl FnOnce(mesh_connector::notify::NotifyTarget),
) {
    if let Err(err) = tauri::Emitter::emit(
        app,
        mesh_connector::BRIDGE_EVENT_NAME,
        mesh_connector::BridgeEventDto::NotificationClicked {
            target: target.clone(),
        },
    ) {
        tracing::warn!("转发通知点击事件失败，暂存待取: {err}");
        on_emit_failed(target);
    }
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
        pub async fn mesh_diagnose_hub_network(
            state: tauri::State<'_, $state>,
            hub_id: String,
        ) -> Result<mesh_connector::NetworkDiagnostics, mesh_protocol::ErrorPayload> {
            <$state as crate::tauri_shared::HubShellState>::client(&state)
                .diagnose_hub_network(&hub_id)
                .await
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

/// 在调用模块生成双端同名的更新状态与配置读取/保存 Tauri 指令（支持自定义版本号解析函数）。
macro_rules! define_shared_updater_commands {
    ($state:ty) => {
        crate::tauri_shared::define_shared_updater_commands!(
            $state,
            crate::tauri_shared::app_version
        );
    };
    ($state:ty, $version_fn:path) => {
        #[tauri::command]
        pub fn mesh_update_state(
            app: tauri::AppHandle,
            state: tauri::State<'_, $state>,
        ) -> mesh_updater::UpdateStateDto {
            state.snapshot(&$version_fn(&app))
        }
        #[tauri::command]
        pub async fn mesh_update_config(app: tauri::AppHandle) -> mesh_updater::UpdaterConfig {
            crate::tauri_shared::load_update_config(&app).await
        }
        #[tauri::command]
        pub async fn mesh_set_update_config(
            app: tauri::AppHandle,
            input: mesh_updater::SetUpdateConfigInput,
        ) -> Result<mesh_updater::UpdaterConfig, mesh_protocol::ErrorPayload> {
            crate::tauri_shared::apply_update_config(&app, input).await
        }
    };
}

pub(crate) use define_shared_hub_commands;
pub(crate) use define_shared_updater_commands;

#[cfg(test)]
mod tests {
    use super::{build_html_preview_response, is_allowed_webview_navigation};

    #[test]
    fn html_preview_response_rejects_foreign_authority_and_multislash_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = mesh_connector::HtmlPreviewStore::new();
        let handle = store.register("<h1>ok</h1>".to_owned())?;
        let id = &handle.id;

        let req = |uri: &str| {
            tauri::http::Request::builder()
                .method("GET")
                .uri(uri)
                .body(Vec::new())
        };
        for allowed in [
            format!("meshpreview://localhost/{id}"),
            format!("http://meshpreview.localhost/{id}"),
            format!("MESHPREVIEW://LOCALHOST/{id}"),
            format!("/{id}"),
        ] {
            assert_eq!(
                build_html_preview_response(&store, &req(&allowed)?).status(),
                200,
                "{allowed}"
            );
        }
        for tpl in [
            "meshpreview://evil.example/{id}",
            "meshpreview://localhost:9000/{id}",
            "meshpreview://user@localhost/{id}",
            "meshpreview://localhost./{id}",
            "https://meshpreview.localhost/{id}",
            "http://meshpreview.localhost:8080/{id}",
            "http://user@meshpreview.localhost/{id}",
            "http://evil.example/{id}",
            "meshpreview://localhost//{id}",
            "meshpreview://localhost////{id}",
            "meshpreview://localhost/sub/{id}",
            "//{id}",
            "////{id}",
            "//evil.example/{id}",
        ] {
            let blocked = tpl.replace("{id}", id);
            if let Ok(r) = req(&blocked) {
                assert_eq!(
                    build_html_preview_response(&store, &r).status(),
                    404,
                    "{blocked}"
                );
            }
        }
        for (uri, hosts) in [
            (format!("/{id}"), &["evil.example"][..]),
            (
                format!("meshpreview://localhost/{id}"),
                &["meshpreview.localhost"][..],
            ),
            (
                format!("meshpreview://localhost/{id}"),
                &["localhost", "evil.example"][..],
            ),
        ] {
            let mut b = tauri::http::Request::builder().method("GET").uri(&uri);
            for h in hosts {
                b = b.header(tauri::http::header::HOST, *h);
            }
            assert_eq!(
                build_html_preview_response(&store, &b.body(Vec::new())?).status(),
                404
            );
        }

        let post = tauri::http::Request::builder()
            .method("POST")
            .uri(format!("meshpreview://evil.example/{id}"))
            .body(Vec::new())?;
        assert_eq!(build_html_preview_response(&store, &post).status(), 405);
        Ok(())
    }
    #[test]
    fn navigation_guard_locks_main_window_to_app_and_preview_origins()
    -> Result<(), Box<dyn std::error::Error>> {
        let check =
            |urls: &[&str], prod: bool, dev: bool| -> Result<(), Box<dyn std::error::Error>> {
                for raw in urls {
                    let url = tauri::Url::parse(raw)?;
                    assert_eq!(is_allowed_webview_navigation(&url, false), prod, "{raw}");
                    assert_eq!(is_allowed_webview_navigation(&url, true), dev, "{raw}");
                }
                Ok(())
            };
        check(
            &[
                "about:blank",
                "tauri://localhost/index.html",
                "http://tauri.localhost/",
                "https://tauri.localhost/settings",
                "meshpreview://localhost/doc-1",
                "http://meshpreview.localhost/doc-1",
                "blob:tauri://localhost/550e8400-e29b-41d4-a716-446655440000",
                "blob:tauri://localhost/550e8400-e29b-41d4-a716-446655440000#page=2",
                "blob:http://tauri.localhost/550e8400-e29b-41d4-a716-446655440000",
                "blob:https://tauri.localhost/550e8400-e29b-41d4-a716-446655440000",
            ],
            true,
            true,
        )?;
        check(
            &[
                "http://localhost:1420/",
                "http://127.0.0.1:1420/app",
                "blob:http://localhost:1420/550e8400-e29b-41d4-a716-446655440000",
                "blob:http://127.0.0.1:1420/550e8400-e29b-41d4-a716-446655440000",
            ],
            false,
            true,
        )?;
        for url in [
            "https://evil.example/ http://evil.example/phish https://localhost:1420/",
            "http://localhost:9999/evil http://127.0.0.1:8080/csrf http://127.0.0.1:18080/hub",
            "blob:http://localhost:9999/550e8400-e29b-41d4-a716-446655440000 http://tauri.localhost:8080/",
            "https://tauri.localhost:8443/ tauri://localhost:1420/ http://meshpreview.localhost:9000/doc-1",
            "meshpreview://localhost:9000/doc-1 https://meshpreview.localhost/doc-1 blob:https://meshpreview.localhost/550e8400",
            "http://tauri.localhost@evil.example/ http://user@tauri.localhost/ https://tauri.localhost.evil.example/",
            "blob:https://evil.example/550e8400 blob:null/550e8400 blob:blob:tauri://localhost/550e8400",
            "blob:http://user@tauri.localhost/550e8400 blob:http://tauri.localhost:8080/550e8400 javascript:alert(1)",
            "file:///etc/passwd data:text/html,<h1>x</h1> about:srcdoc about:blank?foo=1 about:blank#x about:settings",
        ]
        .iter()
        .flat_map(|line| line.split_whitespace())
        {
            let parsed = tauri::Url::parse(url)?;
            assert!(!is_allowed_webview_navigation(&parsed, false), "{url}");
            assert!(!is_allowed_webview_navigation(&parsed, true), "{url}");
        }
        Ok(())
    }
}
