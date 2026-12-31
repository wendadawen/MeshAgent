//! 移动端共享前端热更资源拦截器与主窗口构建器：在原应用源内热切已验签前端包并支持防白屏自动回滚。

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use mesh_protocol::{ErrorCode, ErrorPayload, PROTOCOL_VERSION};
use mesh_updater::{
    ResolvedUiBundle, UpdateKind, UpdateStateDto, VerifiedUiRelease, cleanup_stale_ui_bundles,
    confirm_active_ui_bundle, download_verified_ui_bundle, install_ui_bundle_from_archive,
    load_active_ui_bundle, serve_ui_bundle_file, verify_cached_ui_bundle,
};
use tauri::http::{HeaderValue, Request, Response, StatusCode, header};
use tauri::{AppHandle, Manager};

use crate::tauri_shared::{load_update_config, publish_update_error, publish_update_state};
use crate::updater::{PendingMobileUpdate, UpdaterState};

/// 移动端当前激活的前端热更包状态句柄（线程安全，供 `on_web_resource_request` 零阻塞读取）。
#[derive(Clone, Default)]
pub struct ActiveMobileUiBundle {
    inner: Arc<RwLock<Option<ResolvedUiBundle>>>,
}

impl ActiveMobileUiBundle {
    pub fn load_on_startup(&self, data_dir: &Path, native_version: &str) {
        let resolved = load_active_ui_bundle(data_dir, native_version, PROTOCOL_VERSION, true);
        if let Ok(mut guard) = self.inner.write() {
            *guard = resolved;
        }
        let dir_owned = data_dir.to_path_buf();
        let native_owned = native_version.to_owned();
        tauri::async_runtime::spawn_blocking(move || {
            cleanup_stale_ui_bundles(&dir_owned, &native_owned, PROTOCOL_VERSION);
        });
    }

    pub fn active_dir(&self) -> Option<PathBuf> {
        self.inner
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|b| b.dir.clone()))
    }

    pub fn effective_version(&self, native_version: &str) -> String {
        self.inner
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|b| b.version.clone()))
            .unwrap_or_else(|| native_version.to_owned())
    }

    pub fn set_active(&self, bundle: ResolvedUiBundle) {
        if let Ok(mut guard) = self.inner.write() {
            *guard = Some(bundle);
        }
    }

    pub fn confirm_ready(&self, data_dir: &Path, native_version: &str) {
        let needs_confirm = self
            .inner
            .read()
            .ok()
            .is_some_and(|g| g.as_ref().is_some_and(|b| !b.confirmed));
        if !needs_confirm {
            return;
        }
        if confirm_active_ui_bundle(data_dir, native_version, PROTOCOL_VERSION)
            && let Ok(mut guard) = self.inner.write()
            && let Some(bundle) = guard.as_mut()
        {
            bundle.confirmed = true;
        }
    }
}

/// 将主应用协议请求重定向至已激活的前端热更包目录（保持原 Tauri 源与 HTML CSP，避免丢失 IPC/localStorage）。
pub fn apply_ui_bundle_override(
    store: &ActiveMobileUiBundle,
    request: &Request<Vec<u8>>,
    response: &mut Response<Cow<'static, [u8]>>,
) {
    if cfg!(dev) {
        return;
    }
    let Some(dir) = store.active_dir() else {
        return;
    };
    apply_override_from_dir(&dir, request.uri().path(), response);
}

fn apply_override_from_dir(
    bundle_dir: &Path,
    request_path: &str,
    response: &mut Response<Cow<'static, [u8]>>,
) {
    match serve_ui_bundle_file(bundle_dir, request_path) {
        Some((bytes, mime, is_html)) => {
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            if let Ok(val) = HeaderValue::from_str(mime) {
                headers.insert(header::CONTENT_TYPE, val);
            }
            if is_html {
                headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            } else {
                headers.remove(header::CONTENT_SECURITY_POLICY);
                headers.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
            }
            *response.body_mut() = Cow::Owned(bytes);
        }
        None => {
            // 带扩展名的缺失静态资源显式返回 404，避免把内置 index.html 伪装成新版 JS/CSS 响应。
            let clean = request_path.split(['?', '#']).next().unwrap_or("");
            if Path::new(clean).extension().is_some() {
                *response.status_mut() = StatusCode::NOT_FOUND;
                response
                    .headers_mut()
                    .remove(header::CONTENT_SECURITY_POLICY);
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                *response.body_mut() = Cow::Borrowed(b"Not Found");
            }
        }
    }
}

/// 统一构建主 WebView 窗口（覆盖启动首次创建与 Android Activity 重建），自动挂载热更拦截与导航守卫。
pub fn build_main_window(
    handle: &AppHandle,
    cfg: &tauri::utils::config::WindowConfig,
    store: &ActiveMobileUiBundle,
    #[cfg(target_os = "android")] activity_id: Option<i32>,
) -> tauri::Result<tauri::WebviewWindow> {
    let store_ref = store.clone();
    let builder = tauri::WebviewWindowBuilder::from_config(handle, cfg)?.on_web_resource_request(
        move |request, response| {
            apply_ui_bundle_override(&store_ref, &request, response);
        },
    );
    #[cfg(target_os = "android")]
    let builder = {
        let builder = builder.on_navigation(crate::tauri_shared::is_allowed_main_navigation);
        if let Some(id) = activity_id {
            builder.activity_id(id)
        } else {
            builder
        }
    };
    builder.build()
}

/// 触发主窗口 WebView 立即重载以加载最新激活的前端热更包（不断开后台连接与前台保活服务）。
pub fn reload_main_webview(handle: &AppHandle) {
    let label = handle
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .or_else(|| handle.config().app.windows.first())
        .map(|w| w.label.clone())
        .unwrap_or_else(|| "main".to_owned());
    let app = handle.clone();
    let _ = handle.run_on_main_thread(move || {
        if let Some(win) = app.get_webview_window(&label)
            && let Err(err) = win.reload()
        {
            tracing::warn!("前端热更后重载移动端 WebView 失败: {err}");
        }
    });
}

/// 下载、校验并原子激活移动端共享前端热更包，随后原地重载 WebView（不断后台保活与连接）。
pub struct MobileUiInstallCtx<'a> {
    pub app: &'a AppHandle,
    pub state: &'a UpdaterState,
    pub ui_bundle: &'a ActiveMobileUiBundle,
    pub native_ver: &'a str,
    pub dest_dir: &'a Path,
}

pub async fn install_mobile_ui_bundle(
    ctx: MobileUiInstallCtx<'_>,
    current: String,
    mut pending: PendingMobileUpdate,
    ui_release: VerifiedUiRelease,
) -> Result<(), ErrorPayload> {
    let MobileUiInstallCtx {
        app,
        state,
        ui_bundle,
        native_ver,
        dest_dir,
    } = ctx;
    let version = ui_release.version.clone();
    let archive_path = if let Some(cached) = pending.cached_path.clone()
        && verify_cached_ui_bundle(&cached, dest_dir, &ui_release.sha256, ui_release.size).await
    {
        cached
    } else {
        pending.cached_path = None;
        let cfg = load_update_config(app).await;
        match download_verified_ui_bundle(&ui_release, &current, &cfg, dest_dir, |percent| {
            publish_update_state(
                app,
                state,
                UpdateStateDto::Downloading {
                    current: current.clone(),
                    version: version.clone(),
                    percent,
                    update_kind: Some(UpdateKind::Ui),
                },
            );
        })
        .await
        {
            Ok(path) => path,
            Err(message) => {
                state.set_pending(Some(pending));
                return Err(publish_update_error(
                    app,
                    state,
                    current,
                    ErrorCode::Transport,
                    message,
                ));
            }
        }
    };

    publish_update_state(
        app,
        state,
        UpdateStateDto::Installing {
            current: current.clone(),
            version: version.clone(),
            update_kind: Some(UpdateKind::Ui),
        },
    );

    let data_dir = match app.path().app_data_dir() {
        Ok(dir) => dir,
        Err(err) => {
            pending.cached_path = Some(archive_path);
            state.set_pending(Some(pending));
            return Err(publish_update_error(
                app,
                state,
                current,
                ErrorCode::Storage,
                format!("无法定位应用数据目录: {err}"),
            ));
        }
    };
    let archive_clone = archive_path.clone();
    let release_clone = ui_release.clone();
    let native_owned = native_ver.to_owned();
    let installed = match tauri::async_runtime::spawn_blocking(move || {
        install_ui_bundle_from_archive(&data_dir, &archive_clone, &release_clone, &native_owned)
    })
    .await
    {
        Ok(Ok(bundle)) => bundle,
        Ok(Err(message)) => {
            pending.cached_path = Some(archive_path);
            state.set_pending(Some(pending));
            return Err(publish_update_error(
                app,
                state,
                current,
                ErrorCode::Storage,
                message,
            ));
        }
        Err(err) => {
            pending.cached_path = Some(archive_path);
            state.set_pending(Some(pending));
            return Err(publish_update_error(
                app,
                state,
                current,
                ErrorCode::Storage,
                format!("解包前端热更异常: {err}"),
            ));
        }
    };

    let _ = tokio::fs::remove_file(&archive_path).await;
    ui_bundle.set_active(installed);
    publish_update_state(app, state, UpdateStateDto::UpToDate { current: version });
    reload_main_webview(app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_replaces_assets_strips_non_html_csp_and_404s_missing_asset() {
        let dir =
            std::env::temp_dir().join(format!("mesh-mobile-ui-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).expect("mkdir");
        std::fs::write(dir.join("index.html"), b"<html>hot</html>").expect("html");
        std::fs::write(dir.join("assets/new.js"), b"export default 1;").expect("js");

        let mut html_resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html")
            .header(header::CONTENT_SECURITY_POLICY, "default-src 'self'")
            .body(Cow::Borrowed(&b"<html>old</html>"[..]))
            .expect("resp");
        apply_override_from_dir(&dir, "/", &mut html_resp);
        assert_eq!(html_resp.body().as_ref(), b"<html>hot</html>");
        assert!(
            html_resp
                .headers()
                .contains_key(header::CONTENT_SECURITY_POLICY)
        );
        assert_eq!(
            html_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let mut js_resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html")
            .header(header::CONTENT_SECURITY_POLICY, "default-src 'self'")
            .body(Cow::Borrowed(&b"<html>fallback</html>"[..]))
            .expect("resp");
        apply_override_from_dir(&dir, "/assets/new.js", &mut js_resp);
        assert_eq!(js_resp.body().as_ref(), b"export default 1;");
        assert!(
            !js_resp
                .headers()
                .contains_key(header::CONTENT_SECURITY_POLICY)
        );
        assert_eq!(
            js_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );

        let mut missing_resp = Response::builder()
            .status(StatusCode::OK)
            .body(Cow::Borrowed(&b"<html>fallback</html>"[..]))
            .expect("resp");
        apply_override_from_dir(&dir, "/assets/missing.js", &mut missing_resp);
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
