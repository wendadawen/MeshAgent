//! 窗口几何夹紧、多显示器混合 DPI 坐标系与外框装饰扣除纯算法（无 Tauri 运行时依赖）。

use serde::{Deserialize, Serialize};

pub const FALLBACK_DEFAULT_WIDTH: u32 = 1180;
pub const FALLBACK_DEFAULT_HEIGHT: u32 = 780;
pub const FALLBACK_MIN_WIDTH: u32 = 390;
pub const FALLBACK_MIN_HEIGHT: u32 = 600;

/// 至少有多少宽高（逻辑基准）落在某个显示器工作区内，才认为窗口仍然“找得到”。
const MIN_VISIBLE_WIDTH: u32 = 120;
const MIN_VISIBLE_HEIGHT: u32 = 80;
/// 顶部标题栏可拖拽区域至少保留的可见高度（逻辑基准）。
const TITLEBAR_BAND_HEIGHT: u32 = 36;
const MIN_TITLEBAR_VISIBLE_HEIGHT: u32 = 24;

/// 窗口状态持久化使用的坐标系。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    /// macOS AppKit 逻辑点坐标系。
    Logical,
    /// Windows / Linux 物理像素坐标系。
    Physical,
}

impl CoordSpace {
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Logical
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::Physical
        }
    }
}

/// 窗口外框装饰相对客户区的宽高增量（与当前坐标系一致）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameInsets {
    pub width: u32,
    pub height: u32,
}

/// 单个显示器的可用工作区（已扣除菜单栏 / Dock / 任务栏）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// 显示器缩放因子；`Logical` 坐标系下按 1.0 处理，`Physical` 下按该值放大逻辑阈值。
    pub scale: f64,
}

impl WorkArea {
    fn right_i64(self) -> i64 {
        self.x as i64 + self.width as i64
    }

    fn bottom_i64(self) -> i64 {
        self.y as i64 + self.height as i64
    }

    fn threshold_scale(self, space: CoordSpace) -> f64 {
        match space {
            CoordSpace::Logical => 1.0,
            CoordSpace::Physical => safe_scale_factor(self.scale),
        }
    }
}

/// 持久化到 `window-state.json` 的窗口几何状态（位置为外框原点，宽高为客户区尺寸）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub maximized: bool,
    pub space: CoordSpace,
}

/// 窗口最小与默认尺寸约束（逻辑像素，来源于 `tauri.conf.json`）。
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
            min_width: FALLBACK_MIN_WIDTH,
            min_height: FALLBACK_MIN_HEIGHT,
            default_width: FALLBACK_DEFAULT_WIDTH,
            default_height: FALLBACK_DEFAULT_HEIGHT,
        }
    }
}

const MIN_SCALE_FACTOR: f64 = 0.5;
const MAX_SCALE_FACTOR: f64 = 8.0;

pub(super) fn safe_scale_factor(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(MIN_SCALE_FACTOR, MAX_SCALE_FACTOR)
    } else {
        1.0
    }
}

fn scale_u32(val: u32, scale: f64) -> u32 {
    ((val as f64) * safe_scale_factor(scale))
        .round()
        .clamp(1.0, u32::MAX as f64) as u32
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

/// 计算窗口（含外框）与目标工作区的可见重叠面积；若可见区域过小或标题栏不可触达则返回 `None`。
fn visible_intersection_area(
    bounds: WindowBounds,
    area: WorkArea,
    frame: FrameInsets,
) -> Option<i64> {
    if bounds.width == 0 || bounds.height == 0 || area.width == 0 || area.height == 0 {
        return None;
    }
    let scale = area.threshold_scale(bounds.space);
    let outer_w = bounds.width.saturating_add(frame.width);
    let outer_h = bounds.height.saturating_add(frame.height);

    let bx = bounds.x as i64;
    let by = bounds.y as i64;
    let br = bx + outer_w as i64;
    let bb = by + outer_h as i64;

    let ax = area.x as i64;
    let ay = area.y as i64;
    let ar = area.right_i64();
    let ab = area.bottom_i64();

    let iw = axis_overlap(bx, br, ax, ar);
    let ih = axis_overlap(by, bb, ay, ab);

    let req_w = i64::from(
        scale_u32(MIN_VISIBLE_WIDTH, scale)
            .min(outer_w)
            .min(area.width),
    );
    let req_h = i64::from(
        scale_u32(MIN_VISIBLE_HEIGHT, scale)
            .min(outer_h)
            .min(area.height),
    );
    if iw < req_w || ih < req_h {
        return None;
    }

    let band = scale_u32(TITLEBAR_BAND_HEIGHT, scale).min(outer_h);
    let titlebar_bottom = by + i64::from(band);
    let titlebar_overlap = axis_overlap(by, titlebar_bottom, ay, ab);
    let req_titlebar = i64::from(
        scale_u32(MIN_TITLEBAR_VISIBLE_HEIGHT, scale)
            .min(outer_h)
            .min(area.height),
    );
    if titlebar_overlap < req_titlebar {
        return None;
    }

    Some(iw.saturating_mul(ih))
}

/// 在给定工作区居中放置指定外框尺寸的窗口。
fn center_in_area(area: WorkArea, outer_w: u32, outer_h: u32) -> (i32, i32) {
    let dx = ((area.width as i64 - outer_w as i64) / 2).max(0);
    let dy = ((area.height as i64 - outer_h as i64) / 2).max(0);
    let x = (area.x as i64 + dx).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let y = (area.y as i64 + dy).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    (x, y)
}

/// 将窗口尺寸夹紧在目标工作区内，并按指定坐标夹紧或居中放置。
fn fit_in_area(
    area: WorkArea,
    desired: (u32, u32),
    pos: Option<(i32, i32)>,
    constraints: BoundsConstraints,
    frame: FrameInsets,
    space: CoordSpace,
) -> WindowBounds {
    let scale = area.threshold_scale(space);
    let avail_w = area.width.saturating_sub(frame.width).max(1);
    let avail_h = area.height.saturating_sub(frame.height).max(1);
    let width = clamp_dim(desired.0, scale_u32(constraints.min_width, scale), avail_w);
    let height = clamp_dim(desired.1, scale_u32(constraints.min_height, scale), avail_h);
    let outer_w = width.saturating_add(frame.width);
    let outer_h = height.saturating_add(frame.height);
    let (x, y) = match pos {
        Some((sx, sy)) => {
            let min_x = area.x as i64;
            let max_x = area.x as i64 + area.width.saturating_sub(outer_w) as i64;
            let min_y = area.y as i64;
            let max_y = area.y as i64 + area.height.saturating_sub(outer_h) as i64;
            (
                (sx as i64).clamp(min_x, max_x) as i32,
                (sy as i64).clamp(min_y, max_y) as i32,
            )
        }
        None => center_in_area(area, outer_w, outer_h),
    };
    WindowBounds {
        x,
        y,
        width,
        height,
        maximized: false,
        space,
    }
}

/// 根据历史窗口记录与当前全部可用显示器工作区，计算启动时应当应用的安全窗口范围。
pub fn resolve_window_bounds(
    saved: Option<WindowBounds>,
    monitors: &[WorkArea],
    primary: Option<WorkArea>,
    constraints: BoundsConstraints,
    frame: FrameInsets,
    space: CoordSpace,
) -> Option<WindowBounds> {
    // 过滤 0×0 退化显示器，避免休眠/唤醒瞬态选出无效主屏产出 1×1 不可见窗口。
    let is_valid_area = |area: &WorkArea| area.width > 0 && area.height > 0;
    let fallback = primary
        .filter(is_valid_area)
        .or_else(|| monitors.iter().copied().find(is_valid_area))?;
    let Some(saved) = saved.filter(|b| b.width > 0 && b.height > 0 && b.space == space) else {
        let scale = fallback.threshold_scale(space);
        return Some(fit_in_area(
            fallback,
            (
                scale_u32(constraints.default_width, scale),
                scale_u32(constraints.default_height, scale),
            ),
            None,
            constraints,
            frame,
            space,
        ));
    };

    let matched = monitors
        .iter()
        .copied()
        .filter_map(|area| visible_intersection_area(saved, area, frame).map(|score| (score, area)))
        .max_by_key(|(score, _)| *score)
        .map(|(_, area)| area);

    match matched {
        Some(target) => Some(WindowBounds {
            maximized: saved.maximized,
            ..fit_in_area(
                target,
                (saved.width, saved.height),
                Some((saved.x, saved.y)),
                constraints,
                frame,
                space,
            )
        }),
        None => {
            // 原显示器已拔除或窗口飞出可视区：回拉居中到主屏，并解除可能失效的最大化标记。
            Some(fit_in_area(
                fallback,
                (saved.width, saved.height),
                None,
                constraints,
                frame,
                space,
            ))
        }
    }
}

/// 解析窗口状态 JSON；任意损毁、空内容、非法尺寸或坐标系不匹配一律返回 `None` 走默认回退。
pub fn parse_window_state(raw: &str, expected_space: CoordSpace) -> Option<WindowBounds> {
    let parsed: WindowBounds = serde_json::from_str(raw).ok()?;
    if parsed.width == 0 || parsed.height == 0 || parsed.space != expected_space {
        return None;
    }
    Some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, y: i32, width: u32, height: u32, scale: f64) -> WorkArea {
        WorkArea {
            x,
            y,
            width,
            height,
            scale,
        }
    }

    fn bounds(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        maximized: bool,
        space: CoordSpace,
    ) -> WindowBounds {
        WindowBounds {
            x,
            y,
            width,
            height,
            maximized,
            space,
        }
    }

    #[test]
    fn default_bounds_centered_and_space_mismatch_falls_back() {
        let primary = area(0, 25, 1440, 875, 2.0);
        assert!(parse_window_state("{broken", CoordSpace::Logical).is_none());
        assert!(parse_window_state("", CoordSpace::Logical).is_none());
        assert!(
            parse_window_state(
                r#"{"x":0,"y":0,"width":1000,"height":700,"space":"physical"}"#,
                CoordSpace::Logical
            )
            .is_none()
        );
        let resolved = resolve_window_bounds(
            None,
            &[primary],
            Some(primary),
            BoundsConstraints::default(),
            FrameInsets::default(),
            CoordSpace::Logical,
        );
        assert_eq!(
            resolved,
            Some(bounds(
                130,
                72,
                FALLBACK_DEFAULT_WIDTH,
                FALLBACK_DEFAULT_HEIGHT,
                false,
                CoordSpace::Logical,
            ))
        );
    }

    #[test]
    fn preserves_window_on_negative_coord_and_mixed_dpi_physical_secondary() {
        let primary = area(0, 25, 1440, 875, 2.0);
        let left_ext = area(-1920, 0, 1920, 1080, 1.0);
        let saved = bounds(-1600, 120, 1200, 820, false, CoordSpace::Logical);
        assert_eq!(
            resolve_window_bounds(
                Some(saved),
                &[primary, left_ext],
                Some(primary),
                BoundsConstraints::default(),
                FrameInsets::default(),
                CoordSpace::Logical,
            ),
            Some(saved)
        );

        // Windows/Linux 混合 DPI：主屏 1080p@100%，副屏 4K@200% 起点在 x=1920。
        let win_primary = area(0, 0, 1920, 1040, 1.0);
        let win_4k = area(1920, 0, 3840, 2080, 2.0);
        let frame = FrameInsets {
            width: 16,
            height: 38,
        };
        let on_4k = bounds(2100, 120, 2200, 1400, false, CoordSpace::Physical);
        assert_eq!(
            resolve_window_bounds(
                Some(on_4k),
                &[win_primary, win_4k],
                Some(win_primary),
                BoundsConstraints::default(),
                frame,
                CoordSpace::Physical,
            ),
            Some(on_4k)
        );
    }

    #[test]
    fn clamps_with_frame_insets_and_rescues_unplugged_or_unreachable() {
        let primary = area(0, 25, 1440, 875, 1.0);
        let c = BoundsConstraints::default();
        let frame = FrameInsets {
            width: 16,
            height: 40,
        };

        let unplugged = bounds(1800, 100, 1200, 760, true, CoordSpace::Logical);
        let rescued = resolve_window_bounds(
            Some(unplugged),
            &[primary],
            Some(primary),
            c,
            frame,
            CoordSpace::Logical,
        )
        .expect("拔除外接屏应回拉到主屏");
        assert!(!rescued.maximized);
        assert!(rescued.x >= primary.x);
        assert!(rescued.y >= primary.y);
        assert!(rescued.x as u32 + rescued.width + frame.width <= primary.width);
        assert!(
            rescued.y as u32 + rescued.height + frame.height <= primary.y as u32 + primary.height
        );

        let ultrawide = bounds(50, 50, 2800, 1400, false, CoordSpace::Logical);
        assert_eq!(
            resolve_window_bounds(
                Some(ultrawide),
                &[primary],
                Some(primary),
                c,
                frame,
                CoordSpace::Logical,
            ),
            Some(bounds(
                0,
                25,
                1440 - frame.width,
                875 - frame.height,
                false,
                CoordSpace::Logical,
            ))
        );

        let titlebar_lost = bounds(100, 890, 1000, 700, false, CoordSpace::Logical);
        assert_eq!(
            resolve_window_bounds(
                Some(titlebar_lost),
                &[primary],
                Some(primary),
                c,
                FrameInsets::default(),
                CoordSpace::Logical,
            ),
            Some(bounds(220, 112, 1000, 700, false, CoordSpace::Logical))
        );
        assert_eq!(
            resolve_window_bounds(
                None,
                &[],
                None,
                c,
                FrameInsets::default(),
                CoordSpace::Logical
            ),
            None
        );
    }

    #[test]
    fn skips_degenerate_zero_size_primary_monitor() {
        let zero = area(0, 0, 0, 0, 1.0);
        let secondary = area(0, 0, 1920, 1080, 1.0);
        let c = BoundsConstraints::default();
        let resolved = resolve_window_bounds(
            None,
            &[zero, secondary],
            Some(zero),
            c,
            FrameInsets::default(),
            CoordSpace::Physical,
        )
        .expect("应跳过 0×0 主屏并回落至有效副屏");
        assert_eq!(resolved.width, FALLBACK_DEFAULT_WIDTH);
        assert_eq!(resolved.height, FALLBACK_DEFAULT_HEIGHT);
        assert_eq!(
            resolve_window_bounds(
                None,
                &[zero],
                Some(zero),
                c,
                FrameInsets::default(),
                CoordSpace::Physical
            ),
            None
        );
    }

    #[test]
    fn clamps_extreme_scale_factor_and_keeps_small_maximized_window() {
        assert_eq!(safe_scale_factor(1e-9), MIN_SCALE_FACTOR);
        assert_eq!(safe_scale_factor(0.01), MIN_SCALE_FACTOR);
        assert_eq!(safe_scale_factor(100.0), MAX_SCALE_FACTOR);
        assert_eq!(safe_scale_factor(f64::NAN), 1.0);
        assert_eq!(safe_scale_factor(-2.0), 1.0);
        assert_eq!(safe_scale_factor(2.0), 2.0);

        // 小高度屏幕内最大化窗口（<24px @1x 或 <48px @2x）不得被误判不可达而清空 maximized。
        let small = area(0, 0, 800, 40, 2.0);
        let saved = bounds(0, 0, 800, 40, true, CoordSpace::Physical);
        let c = BoundsConstraints {
            min_width: 100,
            min_height: 20,
            default_width: 400,
            default_height: 40,
        };
        let resolved = resolve_window_bounds(
            Some(saved),
            &[small],
            Some(small),
            c,
            FrameInsets::default(),
            CoordSpace::Physical,
        );
        assert!(resolved.is_some_and(|b| b.maximized));
    }
}
