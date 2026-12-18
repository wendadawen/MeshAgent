//! 桌面主窗口尺寸与位置持久化，以及多显示器热插拔安全夹紧。
//!
//! 所有坐标与尺寸统一使用逻辑像素（logical points），在 macOS 多屏混合缩放
//! （如内置 Retina + 外接 1080p/4K）下与 AppKit / NSWindow 坐标系保持连续一致。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{LogicalPosition, LogicalSize, Monitor, WebviewWindow, Window, WindowEvent};

pub const WINDOW_STATE_FILE: &str = "window-state.json";
pub const DEFAULT_WIDTH: u32 = 1180;
pub const DEFAULT_HEIGHT: u32 = 780;
pub const MIN_WIDTH: u32 = 390;
pub const MIN_HEIGHT: u32 = 600;

/// 至少有多少宽高落在某个显示器工作区内，才认为窗口仍然“找得到”。
const MIN_VISIBLE_WIDTH: u32 = 120;
const MIN_VISIBLE_HEIGHT: u32 = 80;
/// 顶部标题栏可拖拽区域至少保留的可见高度。
const TITLEBAR_BAND_HEIGHT: u32 = 36;
const MIN_TITLEBAR_VISIBLE_HEIGHT: u32 = 24;
/// 连续移动/缩放事件落盘防抖间隔。
const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

/// 单个显示器的可用工作区（已扣除菜单栏 / Dock，逻辑像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl WorkArea {
    fn right_i64(self) -> i64 {
        self.x as i64 + self.width as i64
    }

    fn bottom_i64(self) -> i64 {
        self.y as i64 + self.height as i64
    }
}

/// 持久化到 `window-state.json` 的窗口几何状态（逻辑像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
}

/// 窗口最小与默认尺寸约束（逻辑像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundsConstraints {
    pub min_width: u32,
    pub min_height: u32,
    pub default_width: u32,
    pub default_height: u32,
}

impl Default for BoundsConstraints {
    fn default() -> Self {
        Self {
            min_width: MIN_WIDTH,
            min_height: MIN_HEIGHT,
            default_width: DEFAULT_WIDTH,
            default_height: DEFAULT_HEIGHT,
        }
    }
}

/// 将尺寸夹紧在 `[min_dim, max_dim]` 之间；当屏幕本身小于 `min_dim` 时退化为屏幕可用尺寸。
fn clamp_dim(desired: u32, min_dim: u32, max_dim: u32) -> u32 {
    if max_dim == 0 {
        return desired.max(min_dim);
    }
    if max_dim < min_dim {
        max_dim
    } else {
        desired.clamp(min_dim, max_dim)
    }
}

/// 计算两个矩形在某一轴上的重叠长度（使用 `i64` 防止极端损坏坐标溢出）。
fn axis_overlap(a_start: i64, a_end: i64, b_start: i64, b_end: i64) -> i64 {
    (a_end.min(b_end) - a_start.max(b_start)).max(0)
}

/// 计算窗口与目标工作区的可见重叠面积；若可见区域过小或标题栏不可触达则返回 `None`。
fn visible_intersection_area(bounds: WindowBounds, area: WorkArea) -> Option<i64> {
    if bounds.width == 0 || bounds.height == 0 || area.width == 0 || area.height == 0 {
        return None;
    }
    let bx = bounds.x as i64;
    let by = bounds.y as i64;
    let br = bx + bounds.width as i64;
    let bb = by + bounds.height as i64;

    let ax = area.x as i64;
    let ay = area.y as i64;
    let ar = area.right_i64();
    let ab = area.bottom_i64();

    let iw = axis_overlap(bx, br, ax, ar);
    let ih = axis_overlap(by, bb, ay, ab);

    let req_w = i64::from(MIN_VISIBLE_WIDTH.min(bounds.width).min(area.width));
    let req_h = i64::from(MIN_VISIBLE_HEIGHT.min(bounds.height).min(area.height));
    if iw < req_w || ih < req_h {
        return None;
    }

    // 校验顶部标题栏区域是否仍可点击拖拽，避免窗口顶到菜单栏上方或沉到屏幕底边以下。
    let titlebar_bottom = by + i64::from(TITLEBAR_BAND_HEIGHT.min(bounds.height));
    let titlebar_overlap = axis_overlap(by, titlebar_bottom, ay, ab);
    let req_titlebar = i64::from(MIN_TITLEBAR_VISIBLE_HEIGHT.min(area.height));
    if titlebar_overlap < req_titlebar {
        return None;
    }

    Some(iw.saturating_mul(ih))
}

/// 在给定工作区居中放置指定尺寸的窗口。
fn center_in_area(area: WorkArea, width: u32, height: u32) -> (i32, i32) {
    let dx = ((area.width as i64 - width as i64) / 2).max(0);
    let dy = ((area.height as i64 - height as i64) / 2).max(0);
    let x = (area.x as i64 + dx).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let y = (area.y as i64 + dy).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    (x, y)
}

/// 根据历史窗口记录与当前全部可用显示器工作区，计算启动时应当应用的安全窗口范围。
///
/// - 无历史记录或历史尺寸非法：使用默认 `1180×780` 夹紧并居中到主屏；
/// - 历史坐标命中任一可用显示器（可见交集足够且标题栏可触达）：保留在该屏并夹紧宽高与位置；
/// - 历史坐标落在已拔除的外接屏或不可触达区域：保留合理宽高（夹紧至主屏）并自动回拉居中到主屏。
pub fn resolve_window_bounds(
    saved: Option<WindowBounds>,
    monitors: &[WorkArea],
    primary: Option<WorkArea>,
    constraints: BoundsConstraints,
) -> Option<WindowBounds> {
    let fallback = primary.or_else(|| monitors.first().copied())?;
    let Some(saved) = saved.filter(|b| b.width > 0 && b.height > 0) else {
        let width = clamp_dim(
            constraints.default_width,
            constraints.min_width,
            fallback.width,
        );
        let height = clamp_dim(
            constraints.default_height,
            constraints.min_height,
            fallback.height,
        );
        let (x, y) = center_in_area(fallback, width, height);
        return Some(WindowBounds {
            x,
            y,
            width,
            height,
            maximized: false,
        });
    };

    let matched = monitors
        .iter()
        .copied()
        .filter_map(|area| visible_intersection_area(saved, area).map(|score| (score, area)))
        .max_by_key(|(score, _)| *score)
        .map(|(_, area)| area);

    match matched {
        Some(target) => {
            let width = clamp_dim(saved.width, constraints.min_width, target.width);
            let height = clamp_dim(saved.height, constraints.min_height, target.height);
            let min_x = target.x as i64;
            let max_x = target.x as i64 + target.width.saturating_sub(width) as i64;
            let min_y = target.y as i64;
            let max_y = target.y as i64 + target.height.saturating_sub(height) as i64;
            let x = (saved.x as i64).clamp(min_x, max_x) as i32;
            let y = (saved.y as i64).clamp(min_y, max_y) as i32;
            Some(WindowBounds {
                x,
                y,
                width,
                height,
                maximized: saved.maximized,
            })
        }
        None => {
            // 原显示器已拔除或窗口飞出可视区：回拉居中到主屏，并解除可能失效的最大化标记。
            let width = clamp_dim(saved.width, constraints.min_width, fallback.width);
            let height = clamp_dim(saved.height, constraints.min_height, fallback.height);
            let (x, y) = center_in_area(fallback, width, height);
            Some(WindowBounds {
                x,
                y,
                width,
                height,
                maximized: false,
            })
        }
    }
}

/// 解析窗口状态 JSON；任意损毁、空内容或非法尺寸一律返回 `None` 走默认回退。
pub fn parse_window_state(raw: &str) -> Option<WindowBounds> {
    let parsed: WindowBounds = serde_json::from_str(raw).ok()?;
    if parsed.width == 0 || parsed.height == 0 {
        return None;
    }
    Some(parsed)
}

pub fn load_window_state(path: &Path) -> Option<WindowBounds> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse_window_state(&raw)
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

fn safe_scale_factor(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn monitor_to_work_area(monitor: &Monitor) -> WorkArea {
    let scale = safe_scale_factor(monitor.scale_factor());
    let rect = monitor.work_area();
    let pos = rect.position.to_logical::<f64>(scale);
    let size = rect.size.to_logical::<f64>(scale);
    WorkArea {
        x: pos.x.round() as i32,
        y: pos.y.round() as i32,
        width: size.width.round().max(0.0) as u32,
        height: size.height.round().max(0.0) as u32,
    }
}

#[derive(Default)]
struct StateInner {
    latest: Option<WindowBounds>,
    maximized: bool,
    dirty: bool,
    generation: u64,
}

/// 管理主窗口尺寸位置恢复与防抖落盘。
pub struct WindowStateManager {
    path: PathBuf,
    restored: AtomicBool,
    inner: Mutex<StateInner>,
}

impl WindowStateManager {
    pub fn in_app_dir(app_data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            path: app_data_dir.join(WINDOW_STATE_FILE),
            restored: AtomicBool::new(false),
            inner: Mutex::new(StateInner::default()),
        })
    }

    /// 恢复主窗口几何尺寸与位置（冷启动或窗口重建后调用）。
    pub fn restore(&self, window: &WebviewWindow) {
        let monitors: Vec<WorkArea> = window
            .available_monitors()
            .unwrap_or_default()
            .iter()
            .map(monitor_to_work_area)
            .collect();
        let primary = window
            .primary_monitor()
            .ok()
            .flatten()
            .as_ref()
            .map(monitor_to_work_area);
        let saved = load_window_state(&self.path);
        let resolved =
            resolve_window_bounds(saved, &monitors, primary, BoundsConstraints::default());
        if let Some(bounds) = resolved {
            let _ = window.set_size(LogicalSize::new(bounds.width, bounds.height));
            let _ = window.set_position(LogicalPosition::new(bounds.x, bounds.y));
            if bounds.maximized {
                let _ = window.maximize();
            }
            if let Ok(mut guard) = self.inner.lock() {
                guard.latest = Some(bounds);
                guard.maximized = bounds.maximized;
                guard.dirty = false;
            }
        }
        self.restored.store(true, Ordering::SeqCst);
    }

    /// 响应窗口移动或缩放事件，记录最新普通窗口几何状态并启动防抖落盘。
    pub fn handle_event(self: &Arc<Self>, window: &Window, event: &WindowEvent) {
        if !matches!(event, WindowEvent::Moved(_) | WindowEvent::Resized(_)) {
            return;
        }
        if !self.restored.load(Ordering::SeqCst) {
            return;
        }
        if window.is_minimized().unwrap_or(false) || window.is_fullscreen().unwrap_or(false) {
            return;
        }
        let is_maximized = window.is_maximized().unwrap_or(false);
        let next_generation = {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };
            if is_maximized {
                // 最大化状态下仅更新标记，保留最大化前的正常窗口宽高与位置。
                if guard.maximized {
                    return;
                }
                guard.maximized = true;
                if let Some(ref mut latest) = guard.latest {
                    latest.maximized = true;
                }
            } else {
                let scale = safe_scale_factor(window.scale_factor().unwrap_or(1.0));
                let (Ok(pos), Ok(size)) = (window.outer_position(), window.inner_size()) else {
                    return;
                };
                let lp = pos.to_logical::<f64>(scale);
                let ls = size.to_logical::<f64>(scale);
                let (width, height) = (
                    ls.width.round().max(0.0) as u32,
                    ls.height.round().max(0.0) as u32,
                );
                if width == 0 || height == 0 {
                    return;
                }
                guard.maximized = false;
                guard.latest = Some(WindowBounds {
                    x: lp.x.round() as i32,
                    y: lp.y.round() as i32,
                    width,
                    height,
                    maximized: false,
                });
            }
            guard.dirty = true;
            guard.generation = guard.generation.wrapping_add(1);
            guard.generation
        };

        let manager = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(SAVE_DEBOUNCE).await;
            manager.flush_generation(next_generation);
        });
    }

    /// 仅当防抖代次仍为最新时刷盘，避免旧定时任务覆盖新状态。
    fn flush_generation(&self, expected: u64) {
        let to_save = self.take_dirty(Some(expected));
        self.write_if_some(to_save, "保存窗口状态失败");
    }

    /// 退出或隐藏前同步刷盘，防止防抖窗口内最后一次调整丢失。
    pub fn flush_now(&self) {
        let to_save = self.take_dirty(None);
        self.write_if_some(to_save, "退出前刷盘窗口状态失败");
    }

    fn take_dirty(&self, expected_gen: Option<u64>) -> Option<WindowBounds> {
        let mut guard = self.inner.lock().ok()?;
        if !guard.dirty || expected_gen.is_some_and(|g| guard.generation != g) {
            return None;
        }
        guard.dirty = false;
        guard.latest
    }

    fn write_if_some(&self, to_save: Option<WindowBounds>, label: &str) {
        if let Some(bounds) = to_save
            && let Err(err) = save_window_state_atomic(&self.path, &bounds)
        {
            tracing::warn!("{label}: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, y: i32, width: u32, height: u32) -> WorkArea {
        WorkArea {
            x,
            y,
            width,
            height,
        }
    }

    fn bounds(x: i32, y: i32, width: u32, height: u32, maximized: bool) -> WindowBounds {
        WindowBounds {
            x,
            y,
            width,
            height,
            maximized,
        }
    }

    #[test]
    fn default_bounds_centered_on_primary_when_missing_or_corrupt() {
        let primary = area(0, 25, 1440, 875);
        assert!(parse_window_state("{broken").is_none());
        assert!(parse_window_state("").is_none());
        assert!(parse_window_state(r#"{"x":0,"y":0,"width":0,"height":780}"#).is_none());
        let resolved = resolve_window_bounds(
            None,
            &[primary],
            Some(primary),
            BoundsConstraints::default(),
        );
        assert_eq!(
            resolved,
            Some(bounds(130, 72, DEFAULT_WIDTH, DEFAULT_HEIGHT, false))
        );
    }

    #[test]
    fn preserves_window_on_negative_coordinate_secondary_monitor() {
        let primary = area(0, 25, 1440, 875);
        let left_ext = area(-1920, 0, 1920, 1080);
        let saved = bounds(-1600, 120, 1200, 820, false);
        let resolved = resolve_window_bounds(
            Some(saved),
            &[primary, left_ext],
            Some(primary),
            BoundsConstraints::default(),
        );
        assert_eq!(resolved, Some(saved));
    }

    #[test]
    fn pulls_back_and_centers_when_external_monitor_unplugged() {
        let primary = area(0, 25, 1440, 875);
        let saved = bounds(1800, 100, 1200, 760, true);
        let resolved = resolve_window_bounds(
            Some(saved),
            &[primary],
            Some(primary),
            BoundsConstraints::default(),
        );
        assert_eq!(resolved, Some(bounds(120, 82, 1200, 760, false)));
    }

    #[test]
    fn rescues_when_overlap_too_small_or_titlebar_unreachable() {
        let primary = area(0, 25, 1440, 875);
        let c = BoundsConstraints::default();
        // 仅右侧露出 20px。
        let barely_visible = bounds(1420, 100, 1000, 700, false);
        assert_eq!(
            resolve_window_bounds(Some(barely_visible), &[primary], Some(primary), c),
            Some(bounds(220, 112, 1000, 700, false))
        );
        // 顶部标题栏沉到屏幕底部以下（仅露出 10px）。
        let titlebar_lost = bounds(100, 890, 1000, 700, false);
        assert_eq!(
            resolve_window_bounds(Some(titlebar_lost), &[primary], Some(primary), c),
            Some(bounds(220, 112, 1000, 700, false))
        );
    }

    #[test]
    fn clamps_ultrawide_and_undersized_windows_within_work_area() {
        let laptop = area(0, 25, 1440, 875);
        let c = BoundsConstraints::default();
        let ultrawide = bounds(50, 50, 2800, 1400, false);
        assert_eq!(
            resolve_window_bounds(Some(ultrawide), &[laptop], Some(laptop), c),
            Some(bounds(0, 25, 1440, 875, false))
        );
        let tiny = bounds(100, 100, 120, 200, false);
        let enlarged = resolve_window_bounds(Some(tiny), &[laptop], Some(laptop), c)
            .expect("过小窗口应被抬升至最小宽高");
        assert_eq!((enlarged.width, enlarged.height), (MIN_WIDTH, MIN_HEIGHT));
    }

    #[test]
    fn atomic_save_and_corrupt_file_fallback() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(WINDOW_STATE_FILE);
        let expected = bounds(-120, 64, 1280, 800, false);
        save_window_state_atomic(&path, &expected)?;
        assert_eq!(load_window_state(&path), Some(expected));

        // 模拟磁盘文件损毁。
        std::fs::write(&path, "{not valid json")?;
        assert_eq!(load_window_state(&path), None);
        Ok(())
    }

    #[test]
    fn handles_no_monitors_gracefully() {
        assert_eq!(
            resolve_window_bounds(None, &[], None, BoundsConstraints::default()),
            None
        );
    }
}
