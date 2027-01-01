//! 移动端原生指令、HTML 预览响应适配、WebView 导航守卫与 Android Activity 挂载状态机。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use mesh_connector::notify::{NotifyEngine, NotifyPrefs, NotifyTarget};
use mesh_connector::{
    ConnectionState, HTML_PREVIEW_SCHEME, HtmlPreviewHandle, HtmlPreviewStore, HubClient, HubEntry,
    HubNetworkPatch, NetworkDiagnostics, build_http_preview_response,
};
use mesh_protocol::{Command, ErrorCode, ErrorPayload, Reply};
use tauri::{AppHandle, State};

use crate::notify::{self, ActiveSessionTracker};

/// 追踪 Android Activity 与 WebView 窗口标签的映射：
/// `tao 0.38` + `tauri-runtime-wry 2.14` 上 `win.close()` 不会触发 `Destroyed` 或移除 `"main"`，
/// 故旧窗口尚未销毁时直接分配独立标签（如 `main-<activity_id>`）立即挂载，绝不死等旧窗口销毁。
#[derive(Debug, Default)]
pub struct ActivityMountState {
    activity_to_label: HashMap<i32, String>,
    seq: u64,
}

impl ActivityMountState {
    /// 决策新到达的 `activity_id` 应使用的窗口标签；若该 Activity 对应窗口已存活则返回 `None` 避免重复挂载。
    pub fn plan_window_label(
        &mut self,
        base_label: &str,
        activity_id: i32,
        existing_labels: &HashSet<String>,
    ) -> Option<String> {
        self.activity_to_label
            .retain(|_, label| existing_labels.contains(label));
        if let Some(existing) = self.activity_to_label.get(&activity_id)
            && existing_labels.contains(existing)
        {
            return None;
        }
        let label = if !existing_labels.contains(base_label) {
            base_label.to_owned()
        } else {
            let candidate = format!("{base_label}-{activity_id}");
            if !existing_labels.contains(&candidate) {
                candidate
            } else {
                loop {
                    self.seq = self.seq.wrapping_add(1).max(1);
                    let next = format!("{base_label}-{activity_id}-{}", self.seq);
                    if !existing_labels.contains(&next) {
                        break next;
                    }
                }
            }
        };
        self.activity_to_label.insert(activity_id, label.clone());
        Some(label)
    }

    pub fn clear_activity(&mut self, activity_id: i32) {
        self.activity_to_label.remove(&activity_id);
    }

    pub fn on_window_destroyed(&mut self, label: &str) {
        self.activity_to_label.retain(|_, v| v != label);
    }
}

/// 窗口销毁事件触发时，仅在已无其他存活 WebView 窗口时才重置前台会话、通知就绪态与 HTML 预览存储。
pub fn should_reset_on_window_destroyed<'a>(
    destroyed_label: &str,
    live_labels: impl IntoIterator<Item = &'a str>,
) -> bool {
    !live_labels
        .into_iter()
        .any(|label| label != destroyed_label)
}

pub struct MobileState {
    pub app: AppHandle,
    pub client: HubClient,
    pub notifier: Arc<NotifyEngine>,
    pub active_session: Arc<ActiveSessionTracker>,
    #[cfg(target_os = "android")]
    pub activity_mount: Mutex<ActivityMountState>,
    #[cfg(not(target_os = "android"))]
    pub _activity_mount: Mutex<ActivityMountState>,
}

fn default_mobile_name() -> String {
    #[cfg(target_os = "android")]
    {
        "Android 手机".to_owned()
    }
    #[cfg(not(target_os = "android"))]
    {
        "MeshAgent 移动端".to_owned()
    }
}

#[tauri::command]
pub async fn mesh_list_hubs(state: State<'_, MobileState>) -> Result<Vec<HubEntry>, ErrorPayload> {
    state.client.list_hubs().await
}

#[tauri::command]
pub async fn mesh_pair_hub(
    state: State<'_, MobileState>,
    code: String,
    device_name: Option<String>,
) -> Result<HubEntry, ErrorPayload> {
    state
        .client
        .pair_hub(&code, device_name.as_deref(), default_mobile_name)
        .await
}

#[tauri::command]
pub async fn mesh_remove_hub(
    state: State<'_, MobileState>,
    hub_id: String,
) -> Result<(), ErrorPayload> {
    state.active_session.clear_hub(&hub_id);
    notify::cancel_ids(&state.app, state.notifier.clear_hub(&hub_id));
    let result = state.client.remove_hub(&hub_id).await;
    // 停机窗口期间连接任务仍可能吐出残留事件并回填通知状态，移除完成后再清一次彻底兜底。
    notify::cancel_ids(&state.app, state.notifier.clear_hub(&hub_id));
    result
}

#[tauri::command]
pub async fn mesh_update_hub_network(
    state: State<'_, MobileState>,
    hub_id: String,
    patch: HubNetworkPatch,
) -> Result<HubEntry, ErrorPayload> {
    state.client.update_hub_network(&hub_id, patch).await
}

#[tauri::command]
pub async fn mesh_connect(
    state: State<'_, MobileState>,
    hub_id: String,
) -> Result<(), ErrorPayload> {
    state.client.connect(&hub_id).await
}

#[tauri::command]
pub async fn mesh_disconnect(
    state: State<'_, MobileState>,
    hub_id: String,
) -> Result<(), ErrorPayload> {
    state.client.disconnect(&hub_id).await
}

#[tauri::command]
pub async fn mesh_hub_state(
    state: State<'_, MobileState>,
    hub_id: String,
) -> Result<ConnectionState, ErrorPayload> {
    Ok(state.client.hub_state(&hub_id).await)
}

#[tauri::command]
pub async fn mesh_diagnose_hub_network(
    state: State<'_, MobileState>,
    hub_id: String,
) -> Result<NetworkDiagnostics, ErrorPayload> {
    state.client.diagnose_hub_network(&hub_id).await
}

#[tauri::command]
pub async fn mesh_send_command(
    state: State<'_, MobileState>,
    hub_id: String,
    command: Command,
) -> Result<Reply, ErrorPayload> {
    let reply = state.client.send_command(&hub_id, command).await?;
    state.notifier.observe_reply(&hub_id, &reply);
    Ok(reply)
}

#[tauri::command]
pub fn mesh_dismiss_session_notifications(
    state: State<'_, MobileState>,
    hub_id: String,
    session_id: String,
) {
    let (ids, refreshed) = state.notifier.dismiss_session(&hub_id, &session_id);
    notify::cancel_ids(&state.app, ids);
    notify::refresh_summaries(&state.app, refreshed);
}

#[tauri::command]
pub fn mesh_take_pending_notification(state: State<'_, MobileState>) -> Option<NotifyTarget> {
    state.notifier.take_pending()
}

#[tauri::command]
pub fn mesh_register_html_preview(
    state: State<'_, Arc<HtmlPreviewStore>>,
    html: String,
) -> Result<HtmlPreviewHandle, ErrorPayload> {
    state
        .register(html)
        .map_err(|detail| ErrorPayload::new(ErrorCode::InvalidInput, detail))
}

#[tauri::command]
pub fn mesh_revoke_html_preview(state: State<'_, Arc<HtmlPreviewStore>>, id: String) {
    state.revoke(&id);
}

#[tauri::command]
pub fn mesh_sync_notify_prefs(
    state: State<'_, MobileState>,
    done: bool,
    failed: bool,
    approval: bool,
    sound: bool,
) {
    state.notifier.set_prefs(NotifyPrefs {
        done,
        failed,
        approval,
        sound,
    });
}

#[tauri::command]
pub fn mesh_set_active_session(
    state: State<'_, MobileState>,
    hub_id: Option<String>,
    session_id: Option<String>,
) {
    state
        .active_session
        .set(hub_id.as_deref(), session_id.as_deref());
    if state.active_session.is_foreground()
        && let Some((hub, sid)) = state.active_session.current()
    {
        let (ids, refreshed) = state.notifier.dismiss_session(&hub, &sid);
        notify::cancel_ids(&state.app, ids);
        notify::refresh_summaries(&state.app, refreshed);
    }
}

fn is_valid_preview_host_for_scheme(scheme: &str, host: &str) -> bool {
    if scheme.eq_ignore_ascii_case(HTML_PREVIEW_SCHEME) {
        host.eq_ignore_ascii_case("localhost")
    } else if scheme.eq_ignore_ascii_case("http") {
        let prefix_len = HTML_PREVIEW_SCHEME.len();
        host.len() == prefix_len + ".localhost".len()
            && host
                .get(..prefix_len)
                .is_some_and(|p| p.eq_ignore_ascii_case(HTML_PREVIEW_SCHEME))
            && host
                .get(prefix_len..)
                .is_some_and(|s| s.eq_ignore_ascii_case(".localhost"))
    } else {
        false
    }
}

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
                        is_valid_preview_host_for_scheme(HTML_PREVIEW_SCHEME, raw)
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

/// 将 `mesh_connector::build_http_preview_response` 结果映射为 Tauri HTTP 响应（严格校验单 Host 与单段根路径）。
pub fn build_html_preview_response(
    store: &HtmlPreviewStore,
    request: &tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    use tauri::http::{Response, StatusCode, header};

    let mut hosts = request.headers().get_all(header::HOST).iter();
    let ok = match (hosts.next(), hosts.next()) {
        (None, None) => is_valid_preview_request_uri(request.uri(), None),
        (Some(h), None) => is_valid_preview_request_uri(request.uri(), Some(h)),
        _ => false,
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
        && ((scheme == HTML_PREVIEW_SCHEME && host == Some("localhost"))
            || (scheme == "http"
                && host.and_then(|h| h.strip_suffix(".localhost")) == Some(HTML_PREVIEW_SCHEME)));
    let is_dev_origin = allow_dev_localhost
        && scheme == "http"
        && url.port() == Some(1420)
        && matches!(host, Some("localhost" | "127.0.0.1"));
    is_app_origin || is_preview_origin || is_dev_origin
}

/// 校验主窗口与受控预览帧的导航目标是否属于本应用源，阻止任意外链劫持主窗口。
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
        return inner.scheme() != "blob" && is_allowed_origin(&inner, allow_dev_localhost);
    }
    is_allowed_origin(url, allow_dev_localhost)
}

/// 注册全局 WebView 导航守卫插件：覆盖启动期主窗口与后续任意 `main-<activity_id>` 重建窗口。
pub fn navigation_guard_plugin<R: tauri::Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri::plugin::Builder::new("mesh-nav-guard")
        .on_navigation(|webview, url| {
            let allowed = is_allowed_webview_navigation(url, cfg!(dev));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn activity_mount_allocates_independent_label_when_main_is_still_alive() {
        let mut st = ActivityMountState::default();
        // 1. 尚无窗口时直接使用 "main"。
        assert_eq!(
            st.plan_window_label("main", 10, &set(&[])),
            Some("main".into())
        );
        // 2. 同一 activity_id 窗口已存活时跳过重复挂载。
        assert_eq!(st.plan_window_label("main", 10, &set(&["main"])), None);
        // 3. 新 Activity 到达但旧 "main" 仍未从 windows 移除（tao/wry 僵尸窗口场景）：立即分配独立标签。
        assert_eq!(
            st.plan_window_label("main", 20, &set(&["main"])),
            Some("main-20".into())
        );
        // 4. 连续重建第 3 个 Activity 时继续分配独立标签，互不阻塞。
        assert_eq!(
            st.plan_window_label("main", 30, &set(&["main", "main-20"])),
            Some("main-30".into())
        );
        // 5. 建窗失败回滚后可重试同一 activity_id。
        st.clear_activity(30);
        assert_eq!(
            st.plan_window_label("main", 30, &set(&["main", "main-20"])),
            Some("main-30".into())
        );
        // 6. 旧窗口销毁时若仍有其他活跃窗口，不得误重置全局前台状态；最后一个窗口销毁时才重置。
        st.on_window_destroyed("main");
        assert!(!should_reset_on_window_destroyed(
            "main",
            ["main", "main-20"]
        ));
        assert!(!should_reset_on_window_destroyed("main", ["main-20"]));
        assert!(should_reset_on_window_destroyed("main-20", ["main-20"]));
        assert!(should_reset_on_window_destroyed("main-20", []));
        // 7. "main" 销毁空出后，后续新 Activity 重新复用 "main"。
        assert_eq!(
            st.plan_window_label("main", 40, &set(&["main-20"])),
            Some("main".into())
        );
    }

    #[test]
    fn html_preview_response_and_navigation_guard_enforce_origin_isolation()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = HtmlPreviewStore::new();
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
        for blocked in [
            format!("meshpreview://evil.example/{id}"),
            format!("meshpreview://localhost:9000/{id}"),
            format!("meshpreview://user@localhost/{id}"),
            format!("https://meshpreview.localhost/{id}"),
            format!("meshpreview://localhost/sub/{id}"),
            format!("//{id}"),
        ] {
            if let Ok(r) = req(&blocked) {
                assert_eq!(
                    build_html_preview_response(&store, &r).status(),
                    404,
                    "{blocked}"
                );
            }
        }
        let dup_host = tauri::http::Request::builder()
            .method("GET")
            .uri(format!("meshpreview://localhost/{id}"))
            .header(tauri::http::header::HOST, "localhost")
            .header(tauri::http::header::HOST, "evil.example")
            .body(Vec::new())?;
        assert_eq!(build_html_preview_response(&store, &dup_host).status(), 404);
        let post = tauri::http::Request::builder()
            .method("POST")
            .uri(format!("meshpreview://evil.example/{id}"))
            .body(Vec::new())?;
        assert_eq!(build_html_preview_response(&store, &post).status(), 405);

        for (raw, prod, dev) in [
            ("about:blank", true, true),
            ("tauri://localhost/index.html", true, true),
            ("https://tauri.localhost/settings", true, true),
            ("meshpreview://localhost/doc-1", true, true),
            ("http://meshpreview.localhost/doc-1", true, true),
            ("blob:https://tauri.localhost/550e8400", true, true),
            ("http://localhost:1420/", false, true),
            ("blob:http://127.0.0.1:1420/550e8400", false, true),
            ("https://evil.example/", false, false),
            ("http://localhost:9999/evil", false, false),
            ("http://user@tauri.localhost/", false, false),
            ("blob:https://evil.example/550e8400", false, false),
            ("blob:blob:tauri://localhost/550e8400", false, false),
            ("javascript:alert(1)", false, false),
            ("about:srcdoc", false, false),
        ] {
            let parsed = tauri::Url::parse(raw)?;
            assert_eq!(is_allowed_webview_navigation(&parsed, false), prod, "{raw}");
            assert_eq!(is_allowed_webview_navigation(&parsed, true), dev, "{raw}");
        }
        Ok(())
    }
}
