//! 桌面主窗口尺寸与位置持久化、跨屏恢复与单循环防抖落盘。

mod bounds;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::window::Color;
use tauri::{
    LogicalPosition, LogicalSize, Manager, Monitor, PhysicalPosition, PhysicalSize, Theme,
    WebviewWindow, Window, WindowEvent,
};
use tokio::sync::Notify;

use bounds::safe_scale_factor;
pub use bounds::{
    BoundsConstraints, CoordSpace, FrameInsets, WindowBounds, WorkArea, parse_window_state,
    resolve_window_bounds,
};

pub const WINDOW_STATE_FILE: &str = "window-state.json";
/// 连续移动/缩放事件落盘防抖间隔。
const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);
/// 恢复最大化态后忽略滞后非最大化事件的最长保护窗口。
const MAXIMIZE_RESTORE_GRACE: Duration = Duration::from_millis(600);

const MAX_WINDOW_STATE_BYTES: u64 = 64 * 1024;

pub fn load_window_state(path: &Path, expected_space: CoordSpace) -> Option<WindowBounds> {
    use std::io::Read;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_WINDOW_STATE_BYTES {
        return None;
    }
    let mut raw = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_WINDOW_STATE_BYTES + 1)
        .read_to_string(&mut raw)
        .ok()?;
    (raw.len() as u64 <= MAX_WINDOW_STATE_BYTES)
        .then(|| parse_window_state(&raw, expected_space))?
}

/// 使用同目录临时文件 + 原子 rename 写入窗口状态，避免异常退出留下半截 JSON。
pub fn save_window_state_atomic(path: &Path, bounds: &WindowBounds) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let bytes = serde_json::to_vec_pretty(bounds).map_err(std::io::Error::other)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// 直接从 `tauri.conf.json` 对应窗口配置读取默认与最小尺寸，消除常量双真源。
fn constraints_from_window(window: &WebviewWindow) -> BoundsConstraints {
    let mut out = BoundsConstraints::default();
    if let Some(cfg) = window
        .app_handle()
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == window.label())
    {
        if cfg.width > 0.0 {
            out.default_width = cfg.width.round() as u32;
        }
        if cfg.height > 0.0 {
            out.default_height = cfg.height.round() as u32;
        }
        if let Some(mw) = cfg.min_width.filter(|v| *v > 0.0) {
            out.min_width = mw.round() as u32;
        }
        if let Some(mh) = cfg.min_height.filter(|v| *v > 0.0) {
            out.min_height = mh.round() as u32;
        }
    }
    out
}

fn monitor_to_work_area(monitor: &Monitor, space: CoordSpace) -> WorkArea {
    let scale = safe_scale_factor(monitor.scale_factor());
    let rect = monitor.work_area();
    match space {
        CoordSpace::Logical => {
            let pos = rect.position.to_logical::<f64>(scale);
            let size = rect.size.to_logical::<f64>(scale);
            WorkArea {
                x: pos.x.round() as i32,
                y: pos.y.round() as i32,
                width: size.width.round().max(0.0) as u32,
                height: size.height.round().max(0.0) as u32,
                scale,
            }
        }
        CoordSpace::Physical => WorkArea {
            x: rect.position.x,
            y: rect.position.y,
            width: rect.size.width,
            height: rect.size.height,
            scale,
        },
    }
}

fn read_frame_insets(window: &WebviewWindow, space: CoordSpace) -> FrameInsets {
    let (Ok(outer), Ok(inner)) = (window.outer_size(), window.inner_size()) else {
        return FrameInsets::default();
    };
    let dw = outer.width.saturating_sub(inner.width);
    let dh = outer.height.saturating_sub(inner.height);
    match space {
        CoordSpace::Logical => {
            let scale = safe_scale_factor(window.scale_factor().unwrap_or(1.0));
            FrameInsets {
                width: ((dw as f64) / scale).round().max(0.0) as u32,
                height: ((dh as f64) / scale).round().max(0.0) as u32,
            }
        }
        CoordSpace::Physical => FrameInsets {
            width: dw,
            height: dh,
        },
    }
}

/// 根据窗口当前位置与尺寸及缩放因子构造普通窗口几何状态（优先直接消费事件携带值，降低异构 DPI 混帧）。
fn compute_event_bounds(
    pos: PhysicalPosition<i32>,
    size: PhysicalSize<u32>,
    scale: f64,
    space: CoordSpace,
) -> Option<WindowBounds> {
    let (x, y, width, height) = match space {
        CoordSpace::Logical => {
            let safe_scale = safe_scale_factor(scale);
            let lp = pos.to_logical::<f64>(safe_scale);
            let ls = size.to_logical::<f64>(safe_scale);
            (
                lp.x.round() as i32,
                lp.y.round() as i32,
                ls.width.round().max(0.0) as u32,
                ls.height.round().max(0.0) as u32,
            )
        }
        CoordSpace::Physical => (pos.x, pos.y, size.width, size.height),
    };
    if width == 0 || height == 0 {
        return None;
    }
    Some(WindowBounds {
        x,
        y,
        width,
        height,
        maximized: false,
        space,
    })
}

fn apply_window_bounds(window: &WebviewWindow, bounds: WindowBounds, space: CoordSpace) {
    match space {
        CoordSpace::Logical => {
            let _ = window.set_position(LogicalPosition::new(bounds.x, bounds.y));
            let _ = window.set_size(LogicalSize::new(bounds.width, bounds.height));
        }
        CoordSpace::Physical => {
            let _ = window.set_position(PhysicalPosition::new(bounds.x, bounds.y));
            let _ = window.set_size(PhysicalSize::new(bounds.width, bounds.height));
        }
    }
}

/// 同步系统深浅色对应的外壳底色（与 `clients/ui/src/styles/tokens.css` 的 `--color-bg-side` 保持一致），降低窗口冷启动首帧闪白。
fn apply_theme_background(window: &WebviewWindow) {
    let color = match window.theme().ok() {
        Some(Theme::Dark) => Color(0x0e, 0x0e, 0x10, 0xff),
        _ => Color(0xf2, 0xf2, 0xf4, 0xff),
    };
    let _ = window.set_background_color(Some(color));
}

#[derive(Default)]
struct StateInner {
    latest: Option<WindowBounds>,
    maximized: bool,
    dirty: bool,
    revision: u64,
    maximize_grace_until: Option<Instant>,
}

impl StateInner {
    /// 恢复最大化期间忽略系统滞后派发的非最大化事件，防止覆盖 `maximized = true`。
    fn should_ignore_non_maximized(&mut self, now: Instant) -> bool {
        let Some(until) = self.maximize_grace_until else {
            return false;
        };
        if now < until {
            return true;
        }
        self.maximize_grace_until = None;
        false
    }
}

/// 管理主窗口尺寸位置恢复与单循环防抖落盘。
pub struct WindowStateManager {
    path: PathBuf,
    restored: AtomicBool,
    debouncer_started: AtomicBool,
    notify: Arc<Notify>,
    inner: Mutex<StateInner>,
    write_lock: Mutex<()>,
}

impl WindowStateManager {
    pub fn in_app_dir(app_data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            path: app_data_dir.join(WINDOW_STATE_FILE),
            restored: AtomicBool::new(false),
            debouncer_started: AtomicBool::new(false),
            notify: Arc::new(Notify::new()),
            inner: Mutex::new(StateInner::default()),
            write_lock: Mutex::new(()),
        })
    }

    /// 窗口销毁时标记未恢复态，防止重建窗口完成恢复前被中间态事件覆盖几何。
    pub fn mark_unrestored(&self) {
        self.restored.store(false, Ordering::SeqCst);
    }

    /// 恢复主窗口几何尺寸与位置（冷启动或窗口重建后调用）：
    /// 1. 先复位恢复标记并同步匹配主题的背景色降低首帧闪白；
    /// 2. 在隐藏态设置目标位置与尺寸，跨屏触发外框/DPI 变化时以目标屏真实外框复核一次；
    /// 3. 显示窗口后再按需 `maximize()`，避免部分平台隐藏态最大化忽略普通尺寸或提前显窗。
    pub fn restore(&self, window: &WebviewWindow) {
        self.restored.store(false, Ordering::SeqCst);
        apply_theme_background(window);
        let space = CoordSpace::current();
        let monitors: Vec<WorkArea> = window
            .available_monitors()
            .unwrap_or_default()
            .iter()
            .map(|m| monitor_to_work_area(m, space))
            .collect();
        let primary = window
            .primary_monitor()
            .ok()
            .flatten()
            .as_ref()
            .map(|m| monitor_to_work_area(m, space));
        let constraints = constraints_from_window(window);
        let initial_frame = read_frame_insets(window, space);
        let saved = load_window_state(&self.path, space);
        let mut resolved =
            resolve_window_bounds(saved, &monitors, primary, constraints, initial_frame, space);
        if let Some(bounds) = resolved {
            apply_window_bounds(window, bounds, space);
            // 跨屏移动到目标显示器后，重新读取目标屏外框厚度；若与初始屏不同则重算并复核位置与尺寸。
            let target_frame = read_frame_insets(window, space);
            if target_frame != initial_frame
                && let Some(refined) = resolve_window_bounds(
                    saved,
                    &monitors,
                    primary,
                    constraints,
                    target_frame,
                    space,
                )
            {
                apply_window_bounds(window, refined, space);
                resolved = Some(refined);
            }
        }
        let should_maximize = resolved.is_some_and(|b| b.maximized);
        if let Some(bounds) = resolved
            && let Ok(mut guard) = self.inner.lock()
        {
            guard.latest = Some(bounds);
            guard.maximized = bounds.maximized;
            guard.dirty = false;
            guard.maximize_grace_until = bounds
                .maximized
                .then(|| Instant::now() + MAXIMIZE_RESTORE_GRACE);
        }
        let _ = window.show();
        if should_maximize {
            let _ = window.maximize();
        }
        self.restored.store(true, Ordering::SeqCst);
    }

    /// 启动唯一后台防抖落盘循环（拖拽/缩放期间只发信号不重复 spawn 任务）。
    fn ensure_debouncer(self: &Arc<Self>) {
        if self.debouncer_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let manager = Arc::clone(self);
        let notify = Arc::clone(&self.notify);
        tauri::async_runtime::spawn(async move {
            loop {
                notify.notified().await;
                while tokio::time::timeout(SAVE_DEBOUNCE, notify.notified())
                    .await
                    .is_ok()
                {}
                let writer = Arc::clone(&manager);
                let _ = tokio::task::spawn_blocking(move || {
                    writer.persist_dirty("保存窗口状态失败");
                })
                .await;
            }
        });
    }

    /// 响应窗口移动、缩放或 DPI 变化事件，记录最新普通窗口几何状态并唤醒防抖落盘循环。
    pub fn handle_event(self: &Arc<Self>, window: &Window, event: &WindowEvent) {
        if !matches!(
            event,
            WindowEvent::Moved(_)
                | WindowEvent::Resized(_)
                | WindowEvent::ScaleFactorChanged { .. }
        ) {
            return;
        }
        if !self.restored.load(Ordering::SeqCst) {
            return;
        }
        if window.is_minimized().unwrap_or(false) || window.is_fullscreen().unwrap_or(false) {
            return;
        }
        let is_maximized = window.is_maximized().unwrap_or(false);
        let space = CoordSpace::current();
        let now = Instant::now();
        let changed = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            if is_maximized {
                guard.maximize_grace_until = None;
                if guard.maximized {
                    return;
                }
                guard.maximized = true;
                if let Some(ref mut latest) = guard.latest {
                    latest.maximized = true;
                }
            } else {
                if guard.should_ignore_non_maximized(now) {
                    return;
                }
                let (pos, size, scale) = match space {
                    // macOS 下 outer_position/inner_size/scale_factor 均源自 NSWindow::backingScaleFactor，
                    // 同帧同步读取可严格抵消跨屏 DPI 切换瞬间的倍率错配，避免混用队列旧事件值。
                    CoordSpace::Logical => {
                        let Ok(pos) = window.outer_position() else {
                            return;
                        };
                        let Ok(size) = window.inner_size() else {
                            return;
                        };
                        let Ok(scale) = window.scale_factor() else {
                            return;
                        };
                        (pos, size, scale)
                    }
                    CoordSpace::Physical => {
                        let (pos, size) = match event {
                            WindowEvent::Moved(pos) => {
                                let Ok(size) = window.inner_size() else {
                                    return;
                                };
                                (*pos, size)
                            }
                            WindowEvent::Resized(size) => {
                                let Ok(pos) = window.outer_position() else {
                                    return;
                                };
                                (pos, *size)
                            }
                            WindowEvent::ScaleFactorChanged { .. } => {
                                let Ok(pos) = window.outer_position() else {
                                    return;
                                };
                                let Ok(size) = window.inner_size() else {
                                    return;
                                };
                                (pos, size)
                            }
                            _ => return,
                        };
                        let scale = window.scale_factor().unwrap_or(1.0);
                        (pos, size, scale)
                    }
                };
                let Some(next_bounds) = compute_event_bounds(pos, size, scale, space) else {
                    return;
                };
                guard.maximized = false;
                guard.latest = Some(next_bounds);
            }
            guard.dirty = true;
            guard.revision = guard.revision.wrapping_add(1);
            true
        };
        if changed {
            self.ensure_debouncer();
            self.notify.notify_one();
        }
    }

    /// 退出或隐藏前同步刷盘，串行化在途防抖写入并仅在存在脏状态时写盘。
    pub fn flush_now(&self) {
        self.persist_dirty("退出前刷盘窗口状态失败");
    }

    fn persist_dirty(&self, err_label: &str) {
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((revision, bounds)) = self.snapshot_dirty() else {
            return;
        };
        match save_window_state_atomic(&self.path, &bounds) {
            Ok(()) => self.clear_dirty_if_revision(revision),
            // 写盘失败时保留 dirty 标记，确保后续防抖或退出刷盘仍会重试保存最新几何。
            Err(err) => tracing::warn!("{err_label}: {err}"),
        }
    }

    fn snapshot_dirty(&self) -> Option<(u64, WindowBounds)> {
        let guard = self.inner.lock().ok()?;
        guard
            .dirty
            .then_some(guard.latest)
            .flatten()
            .map(|bounds| (guard.revision, bounds))
    }

    fn clear_dirty_if_revision(&self, revision: u64) {
        if let Ok(mut guard) = self.inner.lock()
            && guard.revision == revision
        {
            guard.dirty = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_event_bounds_scales_logical_and_filters_zero_size() {
        let logical = compute_event_bounds(
            PhysicalPosition::new(200, 100),
            PhysicalSize::new(2000, 1400),
            2.0,
            CoordSpace::Logical,
        );
        assert_eq!(
            logical,
            Some(WindowBounds {
                x: 100,
                y: 50,
                width: 1000,
                height: 700,
                maximized: false,
                space: CoordSpace::Logical,
            })
        );
        let physical = compute_event_bounds(
            PhysicalPosition::new(200, 100),
            PhysicalSize::new(1200, 800),
            1.5,
            CoordSpace::Physical,
        );
        assert_eq!(
            physical,
            Some(WindowBounds {
                x: 200,
                y: 100,
                width: 1200,
                height: 800,
                maximized: false,
                space: CoordSpace::Physical,
            })
        );
        assert_eq!(
            compute_event_bounds(
                PhysicalPosition::new(0, 0),
                PhysicalSize::new(0, 800),
                1.0,
                CoordSpace::Physical,
            ),
            None
        );
    }

    #[test]
    fn maximize_grace_suppresses_queued_non_maximized_events() {
        let t0 = Instant::now();
        let mut state = StateInner {
            maximized: true,
            maximize_grace_until: Some(t0 + MAXIMIZE_RESTORE_GRACE),
            ..Default::default()
        };
        assert!(state.should_ignore_non_maximized(t0 + Duration::from_millis(100)));
        assert!(!state.should_ignore_non_maximized(t0 + MAXIMIZE_RESTORE_GRACE));
        assert!(state.maximize_grace_until.is_none());
    }

    #[test]
    fn atomic_save_and_corrupt_file_fallback() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(WINDOW_STATE_FILE);
        let expected = WindowBounds {
            x: -120,
            y: 64,
            width: 1280,
            height: 800,
            maximized: false,
            space: CoordSpace::Logical,
        };
        save_window_state_atomic(&path, &expected)?;
        assert_eq!(
            load_window_state(&path, CoordSpace::Logical),
            Some(expected)
        );
        assert_eq!(load_window_state(&path, CoordSpace::Physical), None);

        std::fs::write(&path, "{not valid json")?;
        assert_eq!(load_window_state(&path, CoordSpace::Logical), None);
        Ok(())
    }

    #[test]
    fn persist_dirty_keeps_dirty_flag_after_io_error_and_respects_newer_revision()
    -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        // 将目标路径占位为目录，制造确定性写盘失败。
        let blocking_dir = dir.path().join(WINDOW_STATE_FILE);
        std::fs::create_dir_all(&blocking_dir)?;
        let mgr = WindowStateManager::in_app_dir(dir.path());
        let first = WindowBounds {
            x: 10,
            y: 20,
            width: 1000,
            height: 700,
            maximized: false,
            space: CoordSpace::Logical,
        };
        if let Ok(mut guard) = mgr.inner.lock() {
            guard.latest = Some(first);
            guard.dirty = true;
            guard.revision = 1;
        }
        mgr.persist_dirty("测试写盘失败");
        assert!(
            mgr.snapshot_dirty().is_some(),
            "瞬时 I/O 报错后不得清除 dirty 标记"
        );

        // 移除阻塞目录后重试应成功落盘并清空 dirty。
        std::fs::remove_dir(&blocking_dir)?;
        mgr.flush_now();
        assert!(mgr.snapshot_dirty().is_none());
        assert_eq!(
            load_window_state(&blocking_dir, CoordSpace::Logical),
            Some(first)
        );

        // 若旧 revision 写入成功时已有新 revision 到达，必须保持 dirty=true。
        if let Ok(mut guard) = mgr.inner.lock() {
            guard.dirty = true;
            guard.revision = 2;
        }
        mgr.clear_dirty_if_revision(1);
        assert!(mgr.snapshot_dirty().is_some());
        mgr.clear_dirty_if_revision(2);
        assert!(mgr.snapshot_dirty().is_none());
        Ok(())
    }
}
