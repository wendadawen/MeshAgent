//! macOS `Cmd+Q` 双击防误退保护。
//!
//! Tauri 默认 macOS 菜单中的 `PredefinedMenuItem::quit` 会直接调用 AppKit `terminate:`，
//! 跳过 `RunEvent::ExitRequested`。因此本模块仅替换应用菜单中的退出项为受控 `MenuItem`
//! （快捷键 `CmdOrCtrl+Q`），在主窗口可见时要求 1.5 秒内再按一次确认退出：
//! - 窗口已关闭/隐藏：直接退出；
//! - 程序化 `app.exit(code)` / 自动更新 `app.restart()`：携带退出码或绕过菜单，绝不拦截；
//! - Dock 菜单退出 / 系统关机注销：走原生 `terminate:`，绝不阻塞。

use std::time::{Duration, Instant};

use serde::Serialize;

/// 两次 `Cmd+Q` 确认退出的时间窗口。
pub const QUIT_CONFIRM_WINDOW: Duration = Duration::from_millis(1500);
/// 前端可监听的退出确认提示事件名。
pub const QUIT_HINT_EVENT: &str = "mesh://quit-hint";
/// macOS 自定义退出菜单项 ID。
pub const QUIT_MENU_ID: &str = "mesh-quit";

/// `Cmd+Q` 或退出事件判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitDecision {
    /// 首次按下 `Cmd+Q`，拦截本次退出并进入确认窗口。
    InterceptAndArm,
    /// 允许立即退出。
    AllowExit,
}

/// 广播给前端的防误退提示载荷。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuitHintPayload {
    pub armed: bool,
    pub timeout_ms: u64,
    pub message: &'static str,
}

/// 纯时间窗防误退状态机（无 I/O，便于确定性单测）。
#[derive(Debug)]
pub struct QuitGuard {
    window: Duration,
    armed_at: Option<Instant>,
    bypass: bool,
}

impl Default for QuitGuard {
    fn default() -> Self {
        Self::with_window(QUIT_CONFIRM_WINDOW)
    }
}

impl QuitGuard {
    pub fn with_window(window: Duration) -> Self {
        Self {
            window,
            armed_at: None,
            bypass: false,
        }
    }

    /// 处理用户主动触发的 `Cmd+Q` 菜单退出。
    pub fn handle_user_quit(&mut self, now: Instant, has_visible_window: bool) -> QuitDecision {
        if self.bypass || !has_visible_window {
            self.armed_at = None;
            return QuitDecision::AllowExit;
        }
        if let Some(at) = self.armed_at
            && now.saturating_duration_since(at) <= self.window
        {
            self.armed_at = None;
            self.bypass = true;
            return QuitDecision::AllowExit;
        }
        self.armed_at = Some(now);
        QuitDecision::InterceptAndArm
    }

    /// 处理 `RunEvent::ExitRequested`：带退出码的程序化退出/更新重启一律直通；
    /// 无退出码（Tauri 仅在全部窗口已销毁时发出）也直接放行，避免卡死无窗进程。
    pub fn handle_exit_requested(&mut self, code: Option<i32>) -> QuitDecision {
        if code.is_some() || self.bypass {
            self.mark_programmatic_exit();
            return QuitDecision::AllowExit;
        }
        QuitDecision::AllowExit
    }

    /// 标记即将执行程序化退出或更新重启，后续任何用户退出触发均直通。
    pub fn mark_programmatic_exit(&mut self) {
        self.bypass = true;
        self.armed_at = None;
    }

    /// 获取当前挂起的确认时间戳（供定时器精确比对，避免旧定时器误清新一轮确认）。
    pub fn armed_at(&self) -> Option<Instant> {
        self.armed_at
    }

    /// 仅当挂起时间戳匹配且已超时时复位，返回是否确实发生了复位。
    pub fn clear_if_expired(&mut self, now: Instant, expected_at: Instant) -> bool {
        if self.armed_at == Some(expected_at)
            && now.saturating_duration_since(expected_at) >= self.window
        {
            self.armed_at = None;
            return true;
        }
        false
    }
}

#[cfg(target_os = "macos")]
pub use macos::{QuitGuardState, handle_macos_menu_event, install_macos_quit_menu};

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use tauri::menu::{AboutMetadata, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use tauri::{AppHandle, Emitter, Manager, Wry};

    use super::{
        QUIT_CONFIRM_WINDOW, QUIT_HINT_EVENT, QUIT_MENU_ID, QuitDecision, QuitGuard,
        QuitHintPayload,
    };
    use crate::MAIN_WINDOW;
    use crate::window_state::WindowStateManager;

    /// 桌面端 macOS 防误退运行时状态（持有状态机与动态菜单项引用）。
    pub struct QuitGuardState {
        guard: Mutex<QuitGuard>,
        quit_item: MenuItem<Wry>,
        default_label: String,
    }

    impl QuitGuardState {
        pub fn allow_exit_requested(&self, code: Option<i32>) -> QuitDecision {
            let Ok(mut guard) = self.guard.lock() else {
                return QuitDecision::AllowExit;
            };
            guard.handle_exit_requested(code)
        }
    }

    /// 基于 `Menu::default` 重建 macOS 菜单栏，仅将应用子菜单的 Quit 替换为双击确认项。
    pub fn install_macos_quit_menu(app: &AppHandle) -> tauri::Result<Arc<QuitGuardState>> {
        let pkg_info = app.package_info();
        let config = app.config();
        let app_name = pkg_info.name.clone();
        let default_label = format!("退出 {app_name}");
        let quit_item =
            MenuItem::with_id(app, QUIT_MENU_ID, &default_label, true, Some("CmdOrCtrl+Q"))?;

        let about_metadata = AboutMetadata {
            name: Some(app_name.clone()),
            version: Some(pkg_info.version.to_string()),
            copyright: config.bundle.copyright.clone(),
            authors: config.bundle.publisher.clone().map(|p| vec![p]),
            ..Default::default()
        };
        let app_submenu = Submenu::with_items(
            app,
            app_name,
            true,
            &[
                &PredefinedMenuItem::about(app, None, Some(about_metadata))?,
                &PredefinedMenuItem::separator(app)?,
                &PredefinedMenuItem::services(app, None)?,
                &PredefinedMenuItem::separator(app)?,
                &PredefinedMenuItem::hide(app, None)?,
                &PredefinedMenuItem::hide_others(app, None)?,
                &PredefinedMenuItem::separator(app)?,
                &quit_item,
            ],
        )?;

        let menu = Menu::default(app)?;
        let _ = menu.remove_at(0)?;
        menu.insert(&app_submenu, 0)?;
        app.set_menu(menu)?;

        Ok(Arc::new(QuitGuardState {
            guard: Mutex::new(QuitGuard::default()),
            quit_item,
            default_label,
        }))
    }

    /// 处理 macOS 自定义退出菜单项事件。
    pub fn handle_macos_menu_event(app: &AppHandle, event: MenuEvent) {
        if event.id() != QUIT_MENU_ID {
            return;
        }
        let Some(state) = app.try_state::<Arc<QuitGuardState>>() else {
            flush_window_state(app);
            app.exit(0);
            return;
        };
        let has_visible_window = app
            .get_webview_window(MAIN_WINDOW)
            .is_some_and(|w| w.is_visible().unwrap_or(false));
        let now = Instant::now();
        let (decision, armed_at) = {
            let Ok(mut guard) = state.guard.lock() else {
                flush_window_state(app);
                app.exit(0);
                return;
            };
            let decision = guard.handle_user_quit(now, has_visible_window);
            (decision, guard.armed_at())
        };

        match decision {
            QuitDecision::AllowExit => {
                flush_window_state(app);
                app.exit(0);
            }
            QuitDecision::InterceptAndArm => {
                let _ = state.quit_item.set_text("再按一次 ⌘Q 退出");
                let _ = app.emit(
                    QUIT_HINT_EVENT,
                    QuitHintPayload {
                        armed: true,
                        timeout_ms: QUIT_CONFIRM_WINDOW.as_millis() as u64,
                        message: "再按一次 ⌘Q 退出",
                    },
                );
                if let Some(expected_at) = armed_at {
                    let handle = app.clone();
                    let state = Arc::clone(state.inner());
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(QUIT_CONFIRM_WINDOW).await;
                        let expired = state
                            .guard
                            .lock()
                            .is_ok_and(|mut g| g.clear_if_expired(Instant::now(), expected_at));
                        if expired {
                            let label = state.default_label.clone();
                            let item = state.quit_item.clone();
                            let _ = handle.run_on_main_thread(move || {
                                let _ = item.set_text(label);
                            });
                            let _ = handle.emit(
                                QUIT_HINT_EVENT,
                                QuitHintPayload {
                                    armed: false,
                                    timeout_ms: 0,
                                    message: "",
                                },
                            );
                        }
                    });
                }
            }
        }
    }

    fn flush_window_state(app: &AppHandle) {
        if let Some(ws) = app.try_state::<Arc<WindowStateManager>>() {
            ws.flush_now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_quit_intercepts_and_second_within_window_allows() {
        let mut guard = QuitGuard::with_window(Duration::from_millis(1500));
        let t0 = Instant::now();
        assert_eq!(
            guard.handle_user_quit(t0, true),
            QuitDecision::InterceptAndArm
        );
        assert_eq!(guard.armed_at(), Some(t0));

        let t1 = t0 + Duration::from_millis(1200);
        assert_eq!(guard.handle_user_quit(t1, true), QuitDecision::AllowExit);
        assert_eq!(guard.armed_at(), None);
    }

    #[test]
    fn exact_window_boundary_allows_exit_and_after_window_rearms() {
        let mut guard = QuitGuard::with_window(Duration::from_millis(1500));
        let t0 = Instant::now();
        assert_eq!(
            guard.handle_user_quit(t0, true),
            QuitDecision::InterceptAndArm
        );

        // 超过 1.5s 后重置并重新进入拦截态。
        let t_late = t0 + Duration::from_millis(1501);
        assert_eq!(
            guard.handle_user_quit(t_late, true),
            QuitDecision::InterceptAndArm
        );
        assert_eq!(guard.armed_at(), Some(t_late));

        // 恰好 1.5s 边界仍放行。
        let t_exact = t_late + Duration::from_millis(1500);
        assert_eq!(
            guard.handle_user_quit(t_exact, true),
            QuitDecision::AllowExit
        );
    }

    #[test]
    fn stale_timer_does_not_clear_newer_arm() {
        let mut guard = QuitGuard::with_window(Duration::from_millis(1500));
        let t0 = Instant::now();
        assert_eq!(
            guard.handle_user_quit(t0, true),
            QuitDecision::InterceptAndArm
        );

        let t1 = t0 + Duration::from_millis(1600);
        assert_eq!(
            guard.handle_user_quit(t1, true),
            QuitDecision::InterceptAndArm
        );

        // 旧定时器晚到，不应清掉 t1。
        assert!(!guard.clear_if_expired(t1 + Duration::from_millis(100), t0));
        assert_eq!(guard.armed_at(), Some(t1));

        // 真正过期后才清空。
        assert!(guard.clear_if_expired(t1 + Duration::from_millis(1500), t1));
        assert_eq!(guard.armed_at(), None);
    }

    #[test]
    fn hidden_window_and_programmatic_exit_or_restart_always_bypass() {
        let mut guard = QuitGuard::with_window(Duration::from_millis(1500));
        let t0 = Instant::now();
        assert_eq!(guard.handle_user_quit(t0, false), QuitDecision::AllowExit);

        // 即使处于确认窗挂起态，带退出码的程序化退出/更新重启也必须直通。
        assert_eq!(
            guard.handle_user_quit(t0, true),
            QuitDecision::InterceptAndArm
        );
        assert_eq!(
            guard.handle_exit_requested(Some(0)),
            QuitDecision::AllowExit
        );
        assert_eq!(
            guard.handle_exit_requested(Some(tauri::RESTART_EXIT_CODE)),
            QuitDecision::AllowExit
        );

        // 无可见窗口（Tauri 仅在全部窗口销毁时发 code=None）直接放行。
        assert_eq!(guard.handle_exit_requested(None), QuitDecision::AllowExit);

        // 显式标记程序化退出后，不再拦截。
        guard.mark_programmatic_exit();
        assert_eq!(guard.handle_user_quit(t0, true), QuitDecision::AllowExit);
    }
}
