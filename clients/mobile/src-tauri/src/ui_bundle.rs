//! 移动端共享前端热更资源拦截器与主窗口构建器：预解析根目录 + 有界只读内存 LRU 缓存 + 防白屏自动回滚看门狗。

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use mesh_protocol::{ErrorCode, ErrorPayload, PROTOCOL_VERSION};
use mesh_updater::{
    ResolvedUiBundle, UpdateErrorReason, UpdateKind, UpdateStateDto, VerifiedUiRelease,
    cleanup_stale_ui_bundles, clear_active_ui_bundle, confirm_active_ui_bundle,
    download_verified_ui_bundle, install_ui_bundle_from_archive, load_active_ui_bundle,
    serve_ui_bundle_file_in_canon_root, verify_cached_ui_bundle,
};
use tauri::http::{HeaderValue, Request, Response, StatusCode, header};
use tauri::{AppHandle, Manager};

use crate::updater::{
    PendingMobileUpdate, UpdaterState, load_update_config, publish_update_error,
    publish_update_state,
};

const ASSET_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const ASSET_CACHE_MAX_KEY_LEN: usize = 512;
const UI_CONFIRM_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(15);

async fn watchdog_wait() {
    tokio::time::sleep(UI_CONFIRM_WATCHDOG_TIMEOUT).await
}

type CachedAsset = (Arc<[u8]>, &'static str, bool);

#[derive(Default)]
struct AssetLruCache {
    entries: HashMap<String, (u64, CachedAsset)>,
    total_bytes: usize,
    tick: u64,
    max_bytes: usize,
}

impl AssetLruCache {
    fn with_capacity(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            ..Default::default()
        }
    }

    fn get(&mut self, key: &str) -> Option<CachedAsset> {
        let next_tick = self.tick.wrapping_add(1);
        self.tick = next_tick;
        let entry = self.entries.get_mut(key)?;
        entry.0 = next_tick;
        Some(entry.1.clone())
    }

    fn insert(&mut self, key: String, asset: CachedAsset) {
        let size = asset.0.len();
        if size > self.max_bytes || key.len() > ASSET_CACHE_MAX_KEY_LEN {
            return;
        }
        if let Some((_, old)) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.0.len());
        }
        while self.total_bytes.saturating_add(size) > self.max_bytes {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((_, evicted)) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.0.len());
            }
        }
        let next_tick = self.tick.wrapping_add(1);
        self.tick = next_tick;
        self.total_bytes = self.total_bytes.saturating_add(size);
        self.entries.insert(key, (next_tick, asset));
    }
}

struct LoadedMobileUiBundle {
    version: String,
    confirmed: AtomicBool,
    canon_root: PathBuf,
    cache: Mutex<AssetLruCache>,
}

impl LoadedMobileUiBundle {
    fn new(bundle: ResolvedUiBundle, max_cache_bytes: usize) -> Option<Arc<Self>> {
        let canon_root = std::fs::canonicalize(&bundle.dir).ok()?;
        Some(Arc::new(Self {
            version: bundle.version,
            confirmed: AtomicBool::new(bundle.confirmed),
            canon_root,
            cache: Mutex::new(AssetLruCache::with_capacity(max_cache_bytes)),
        }))
    }

    fn is_confirmed(&self) -> bool {
        self.confirmed.load(Ordering::Acquire)
    }

    fn serve(&self, request_path: &str) -> Option<CachedAsset> {
        let key = request_path.split(['?', '#']).next().unwrap_or("");
        if let Ok(mut guard) = self.cache.lock()
            && let Some(hit) = guard.get(key)
        {
            return Some(hit);
        }
        let (bytes, mime, is_html) =
            serve_ui_bundle_file_in_canon_root(&self.canon_root, request_path)?;
        let shared: Arc<[u8]> = Arc::from(bytes);
        let entry = (Arc::clone(&shared), mime, is_html);
        if let Ok(mut guard) = self.cache.lock() {
            guard.insert(key.to_owned(), entry.clone());
        }
        Some(entry)
    }
}

/// 移动端当前激活的前端热更包状态句柄（原子替换 `Arc`，热路径零 syscall / 零阻塞读取）。
#[derive(Clone, Default)]
pub struct ActiveMobileUiBundle {
    inner: Arc<RwLock<Option<Arc<LoadedMobileUiBundle>>>>,
    watchdog_gen: Arc<AtomicU64>,
}

impl ActiveMobileUiBundle {
    pub fn load_on_startup(&self, data_dir: &Path, native_version: &str) {
        let loaded = load_active_ui_bundle(data_dir, native_version, PROTOCOL_VERSION, true)
            .and_then(|b| LoadedMobileUiBundle::new(b, ASSET_CACHE_MAX_BYTES));
        if let Ok(mut guard) = self.inner.write() {
            *guard = loaded;
        }
        let dir_owned = data_dir.to_path_buf();
        let native_owned = native_version.to_owned();
        tauri::async_runtime::spawn_blocking(move || {
            cleanup_stale_ui_bundles(&dir_owned, &native_owned, PROTOCOL_VERSION);
        });
    }

    /// 保活进程下新 Activity 挂载时按需递增未确认包的 `boot_attempts`；超限时自动清空内存与磁盘回落内置前端。
    #[cfg(any(target_os = "android", test))]
    pub fn record_unconfirmed_boot(&self, data_dir: &Path, native_version: &str) -> bool {
        if !self.is_unconfirmed() {
            return false;
        }
        let next = load_active_ui_bundle(data_dir, native_version, PROTOCOL_VERSION, true)
            .and_then(|b| LoadedMobileUiBundle::new(b, ASSET_CACHE_MAX_BYTES));
        let still_unconfirmed = next.as_ref().is_some_and(|b| !b.is_confirmed());
        if let Ok(mut guard) = self.inner.write() {
            *guard = next;
        }
        still_unconfirmed
    }

    fn loaded_snapshot(&self) -> Option<Arc<LoadedMobileUiBundle>> {
        self.inner.read().ok().and_then(|g| g.clone())
    }

    pub fn is_unconfirmed(&self) -> bool {
        self.loaded_snapshot().is_some_and(|b| !b.is_confirmed())
    }

    pub fn effective_version(&self, native_version: &str) -> String {
        self.loaded_snapshot()
            .map(|b| b.version.clone())
            .unwrap_or_else(|| native_version.to_owned())
    }

    pub fn set_active(&self, bundle: ResolvedUiBundle) {
        self.watchdog_gen.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.inner.write() {
            *guard = LoadedMobileUiBundle::new(bundle, ASSET_CACHE_MAX_BYTES);
        }
    }

    pub fn clear_active(&self) {
        self.watchdog_gen.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.inner.write() {
            *guard = None;
        }
    }

    pub fn confirm_ready(&self, data_dir: &Path, native_version: &str) {
        let Some(current) = self.loaded_snapshot().filter(|b| !b.is_confirmed()) else {
            return;
        };
        if confirm_active_ui_bundle(data_dir, native_version, PROTOCOL_VERSION) {
            current.confirmed.store(true, Ordering::Release);
            self.watchdog_gen.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// 启动有界首屏确认看门狗：超时前未收到前端 `mesh_update_state` 确认则自动回滚至内置前端并重载 WebView。
    pub fn arm_confirm_watchdog(&self, app: AppHandle, data_dir: PathBuf) {
        self.spawn_confirm_watchdog(data_dir, watchdog_wait(), move || reload_main_webview(&app));
    }

    fn spawn_confirm_watchdog<F, R>(&self, data_dir: PathBuf, wait_fut: F, on_rollback: R)
    where
        F: Future<Output = ()> + Send + 'static,
        R: FnOnce() + Send + 'static,
    {
        let Some(active) = self.loaded_snapshot().filter(|b| !b.is_confirmed()) else {
            return;
        };
        let expected_version = active.version.clone();
        let expected_gen = self.watchdog_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let store = self.clone();
        tauri::async_runtime::spawn(async move {
            wait_fut.await;
            if store.watchdog_gen.load(Ordering::Acquire) != expected_gen {
                return;
            }
            if !store
                .loaded_snapshot()
                .is_some_and(|b| !b.is_confirmed() && b.version == expected_version)
            {
                return;
            }
            tracing::warn!(
                version = %expected_version,
                "移动端热更前端包未在限时内确认首屏就绪，自动清除并回落内置前端"
            );
            let _ = tauri::async_runtime::spawn_blocking(move || clear_active_ui_bundle(&data_dir))
                .await;
            store.clear_active();
            on_rollback();
        });
    }
}

/// 将主应用协议请求重定向至已激活的前端热更包内存缓存/目录（保持原 Tauri 源与 HTML CSP）。
pub fn apply_ui_bundle_override(
    store: &ActiveMobileUiBundle,
    request: &Request<Vec<u8>>,
    response: &mut Response<Cow<'static, [u8]>>,
) {
    if cfg!(dev) {
        return;
    }
    let Some(loaded) = store.loaded_snapshot() else {
        return;
    };
    apply_override_from_loaded(&loaded, request.uri().path(), response);
}

fn apply_override_from_loaded(
    loaded: &LoadedMobileUiBundle,
    request_path: &str,
    response: &mut Response<Cow<'static, [u8]>>,
) {
    match loaded.serve(request_path) {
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
            *response.body_mut() = Cow::Owned(bytes.to_vec());
        }
        None => {
            let clean = request_path.split(['?', '#']).next().unwrap_or("");
            if Path::new(clean).extension().is_some() {
                *response.status_mut() = StatusCode::NOT_FOUND;
                let headers = response.headers_mut();
                headers.remove(header::CONTENT_SECURITY_POLICY);
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                *response.body_mut() = Cow::Borrowed(b"Not Found");
            }
        }
    }
}

/// 统一构建主 WebView 窗口（导航守卫已由全局 `navigation_guard_plugin` 覆盖，避免重复挂载）。
pub fn build_main_window(
    handle: &AppHandle,
    cfg: &tauri::utils::config::WindowConfig,
    store: &ActiveMobileUiBundle,
    label_override: Option<&str>,
    #[cfg(target_os = "android")] activity_id: Option<i32>,
) -> tauri::Result<tauri::WebviewWindow> {
    let mut window_cfg = cfg.clone();
    if let Some(label) = label_override {
        window_cfg.label = label.to_owned();
    }
    let store_ref = store.clone();
    let builder = tauri::WebviewWindowBuilder::from_config(handle, &window_cfg)?
        .on_web_resource_request(move |request, response| {
            apply_ui_bundle_override(&store_ref, &request, response);
        });
    #[cfg(target_os = "android")]
    let builder = if let Some(id) = activity_id {
        builder.activity_id(id)
    } else {
        builder
    };
    builder.build()
}

/// 遍历当前全部活跃 WebView 窗口触发重载（兼容 `"main"` 与 `"main-<activity_id>"` 标签）。
pub fn reload_main_webview(handle: &AppHandle) {
    let app = handle.clone();
    let _ = handle.run_on_main_thread(move || {
        for win in app.webview_windows().values() {
            if let Err(err) = win.reload() {
                tracing::warn!(
                    label = win.label(),
                    "前端热更后重载移动端 WebView 失败: {err}"
                );
            }
        }
    });
}

/// 下载、校验并原子激活移动端共享前端热更包，随后原地重载 WebView 并启动 15s 防白屏确认看门狗。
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
    let target = pending.release.target();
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
                    UpdateErrorReason::Download,
                    target,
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

    let fail_storage = |pending: PendingMobileUpdate, message: String| -> ErrorPayload {
        state.set_pending(Some(pending));
        publish_update_error(
            app,
            state,
            current.clone(),
            ErrorCode::Storage,
            UpdateErrorReason::Install,
            target.clone(),
            message,
        )
    };
    let data_dir = match app.path().app_data_dir() {
        Ok(dir) => dir,
        Err(err) => {
            pending.cached_path = Some(archive_path);
            return Err(fail_storage(
                pending,
                format!("无法定位应用数据目录: {err}"),
            ));
        }
    };
    let (archive_clone, release_clone, native_owned, data_dir_for_install) = (
        archive_path.clone(),
        ui_release.clone(),
        native_ver.to_owned(),
        data_dir.clone(),
    );
    let install_res = tauri::async_runtime::spawn_blocking(move || {
        install_ui_bundle_from_archive(
            &data_dir_for_install,
            &archive_clone,
            &release_clone,
            &native_owned,
        )
    })
    .await
    .map_err(|err| format!("解包前端热更异常: {err}"))
    .and_then(|res| res);
    let installed = match install_res {
        Ok(bundle) => bundle,
        Err(message) => {
            pending.cached_path = Some(archive_path);
            return Err(fail_storage(pending, message));
        }
    };

    let _ = tokio::fs::remove_file(&archive_path).await;
    ui_bundle.set_active(installed);
    publish_update_state(app, state, UpdateStateDto::UpToDate { current: version });
    ui_bundle.arm_confirm_watchdog(app.clone(), data_dir);
    reload_main_webview(app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_active_bundle(root: &Path, version: &str, confirmed: bool) -> PathBuf {
        let bundle_dir = root.join("ui-bundles").join(format!("v{version}"));
        std::fs::create_dir_all(bundle_dir.join("assets")).expect("mkdir");
        std::fs::write(bundle_dir.join("index.html"), b"<html>hot</html>").expect("html");
        std::fs::write(bundle_dir.join("assets/new.js"), b"export default 1;").expect("js");
        let active = format!(
            r#"{{"version":"{version}","min_native_version":"0.10.0","protocol_version":{PROTOCOL_VERSION},"bundle_dir":"v{version}","confirmed":{confirmed},"boot_attempts":0}}"#
        );
        std::fs::write(root.join("ui-bundles/active.json"), active).expect("active");
        bundle_dir
    }

    fn mk_resp(body: &'static [u8], with_csp: bool) -> Response<Cow<'static, [u8]>> {
        let mut b = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html");
        if with_csp {
            b = b.header(header::CONTENT_SECURITY_POLICY, "default-src 'self'");
        }
        b.body(Cow::Borrowed(body)).expect("resp")
    }

    #[test]
    fn override_uses_lru_cache_strips_non_html_csp_and_404s_missing_asset() {
        let dir =
            std::env::temp_dir().join(format!("mesh-mobile-ui-override-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bundle_dir = write_active_bundle(&dir, "0.10.5", true);
        let loaded = LoadedMobileUiBundle::new(
            ResolvedUiBundle {
                version: "0.10.5".into(),
                dir: bundle_dir.clone(),
                confirmed: true,
            },
            1024,
        )
        .expect("loaded");

        let mut html_resp = mk_resp(b"<html>old</html>", true);
        apply_override_from_loaded(&loaded, "/", &mut html_resp);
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

        let mut js_resp = mk_resp(b"<html>fallback</html>", true);
        apply_override_from_loaded(&loaded, "/assets/new.js", &mut js_resp);
        assert_eq!(js_resp.body().as_ref(), b"export default 1;");
        assert!(
            !js_resp
                .headers()
                .contains_key(header::CONTENT_SECURITY_POLICY)
        );

        // 命中内存 LRU 缓存后即使磁盘文件被删仍可零 syscall 返回。
        std::fs::remove_file(bundle_dir.join("assets/new.js")).expect("rm");
        let mut cached_resp = mk_resp(b"", false);
        apply_override_from_loaded(&loaded, "/assets/new.js?v=1", &mut cached_resp);
        assert_eq!(cached_resp.body().as_ref(), b"export default 1;");

        let mut missing_resp = mk_resp(b"<html>fallback</html>", false);
        apply_override_from_loaded(&loaded, "/assets/missing.js", &mut missing_resp);
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_setup_can_schedule_watchdog() {
        let _ = tauri::async_runtime::handle();
        drop(watchdog_wait());
    }

    #[tokio::test]
    async fn watchdog_rolls_back_unconfirmed_bundle_and_cancels_on_confirm() {
        let dir =
            std::env::temp_dir().join(format!("mesh-mobile-ui-watchdog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ActiveMobileUiBundle::default();
        let activate = |ver: &str| {
            let bundle_dir = write_active_bundle(&dir, ver, false);
            store.set_active(ResolvedUiBundle {
                version: ver.into(),
                dir: bundle_dir,
                confirmed: false,
            });
        };

        // 1. 未确认超时：自动清除 active.json + 清空内存 + 触发重载回调。
        activate("0.10.9");
        let (rolled_tx, rolled_rx) = tokio::sync::oneshot::channel();
        store.spawn_confirm_watchdog(dir.clone(), async {}, move || {
            let _ = rolled_tx.send(());
        });
        tokio::time::timeout(Duration::from_secs(2), rolled_rx)
            .await
            .expect("应触发回滚重载")
            .expect("channel");
        assert!(!dir.join("ui-bundles/active.json").exists());
        assert_eq!(store.effective_version("0.10.0"), "0.10.0");

        // 2. 超时前收到 confirm_ready：看门狗自动失效，不回滚。
        activate("0.10.9");
        let (fire_tx2, fire_rx2) = tokio::sync::oneshot::channel::<()>();
        let (rollback, cancelled) = tokio::sync::oneshot::channel();
        store.spawn_confirm_watchdog(
            dir.clone(),
            async move {
                let _ = fire_rx2.await;
            },
            move || {
                let _ = rollback.send(());
            },
        );
        store.confirm_ready(&dir, "0.10.0");
        let _ = fire_tx2.send(());
        assert!(
            tokio::time::timeout(Duration::from_secs(2), cancelled)
                .await
                .expect("看门狗应结束")
                .is_err()
        );
        assert_eq!(store.effective_version("0.10.0"), "0.10.9");

        // 3. 保活进程下新 Activity 挂载重复 record_unconfirmed_boot 达到上限后自动回滚。
        activate("0.10.10");
        assert!(store.record_unconfirmed_boot(&dir, "0.10.0"));
        assert!(store.record_unconfirmed_boot(&dir, "0.10.0"));
        assert!(!store.record_unconfirmed_boot(&dir, "0.10.0"));
        assert!(!dir.join("ui-bundles/active.json").exists());
        assert_eq!(store.effective_version("0.10.0"), "0.10.0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
