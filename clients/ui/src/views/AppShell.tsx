// 应用骨架：宽屏「侧栏 + 主区 + 右侧工作区」三栏，窄屏三页滑动切换；全局快捷键与拖动调宽。

import { lazy, Suspense, useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { isEditableTarget, isNativeImeEvent } from "../components/keys";
import { Lightbox, Toasts } from "../components/overlays";
import { openNewChat, selectSession } from "../state/actions";
import { BACK_PRIORITY, registerBackHandler } from "../state/back";
import { capabilities } from "../state/connection";
import { popNativeBrowserOverlay, pushNativeBrowserOverlay } from "../state/desktopBrowser";
import { downloadFile } from "../state/downloads";
import { PANEL_WIDTH_MAX, SIZE, usePrefs } from "../state/prefs";
import { isInteractive } from "../state/reconnectGrace";
import { sessionById } from "../state/sessionIndex";
import { dismissToast, useMesh } from "../state/store";
import {
  getNextTriageSession,
  getPingPongTarget,
  recordMruSession,
  resetMruSessions,
} from "../state/triage";
import {
  closeDialog,
  openLightbox,
  openSettings,
  setNarrowView,
  togglePanelMaximized,
} from "../state/ui";
import { ChatView } from "./chat/ChatView";
import { ConnBanner } from "./ConnBanner";
import { UpdateBanner } from "./UpdateBanner";
import { Dialogs } from "./dialogs/AddHubDialog";
import { clamp, useDragSize, useModalBack, useNarrow } from "./hooks";
import { QuickSwitcher } from "./sidebar/QuickSwitcher";
import { Sidebar } from "./sidebar/Sidebar";
import styles from "./AppShell.module.css";

const SettingsView = lazy(() =>
  import("./settings/SettingsView").then((m) => ({ default: m.SettingsView })),
);
const Workspace = lazy(() =>
  import("./workspace/Workspace").then((m) => ({ default: m.Workspace })),
);

const MAIN_SAFE_MIN_WIDTH = 300;
const FOCUSABLE_SELECTOR =
  'button:not([disabled]):not([tabindex="-1"]), a[href], input:not([disabled]):not([type="hidden"]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

function tryFocus(el: HTMLElement | null): boolean {
  if (!el || el.hasAttribute("disabled")) return false;
  el.focus();
  return document.activeElement === el;
}

function focusRegion(container: HTMLElement | null, preferredSelector?: string) {
  if (!container) return;
  if (preferredSelector) {
    for (const preferred of container.querySelectorAll<HTMLElement>(preferredSelector)) {
      if (tryFocus(preferred)) return;
    }
  }
  for (const candidate of container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)) {
    if (tryFocus(candidate)) return;
  }
  container.focus();
}

function StoreToasts() {
  const toasts = useMesh((s) => s.toasts);
  return <Toasts items={toasts} onClose={dismissToast} />;
}

export function AppShell() {
  const narrow = useNarrow();
  const narrowRef = useRef(narrow);
  narrowRef.current = narrow;
  const collapsed = usePrefs((s) => s.sideCollapsed);
  const panelExpandedPref = usePrefs((s) => s.panelExpanded);
  const panelMaximized = usePrefs((s) => s.panelMaximized);
  const [quickOpen, setQuickOpen] = useState(false);
  const appRef = useRef<HTMLDivElement | null>(null);
  const sideRef = useRef<HTMLElement | null>(null);
  const mainRef = useRef<HTMLElement | null>(null);
  const panelRef = useRef<HTMLElement | null>(null);
  const pendingExpandFocusRef = useRef(false);
  const pendingCollapseFocusRef = useRef(false);
  const hydratedPanelRef = useRef(false);
  const sideRafRef = useRef<number | null>(null);
  const panelRafRef = useRef<number | null>(null);
  const sidePendingRef = useRef(0);
  const panelPendingRef = useRef(0);
  const hubId = useMesh((s) => s.hubId);
  const activeId = useMesh((s) => s.activeId);
  const hasActiveSession = useMesh((s) =>
    Boolean(s.activeId && sessionById(s.sessions, s.activeId)),
  );
  const mode = useMesh((s) => s.mode);
  const view = useMesh((s) => s.narrowView);
  const dialog = useMesh((s) => s.dialog);
  const panelOpen = useMesh((s) => (s.activeId ? (s.panels[s.activeId]?.open ?? false) : false));
  const lightbox = useMesh((s) => s.lightbox);
  const setPrefs = usePrefs((s) => s.set);
  const sideCollapsed = !narrow && collapsed;
  const setCollapsed = (next: boolean | ((v: boolean) => boolean)) => {
    const cur = usePrefs.getState().sideCollapsed;
    setPrefs({ sideCollapsed: typeof next === "function" ? next(cur) : next });
  };

  useEffect(() => {
    resetMruSessions();
    hydratedPanelRef.current = false;
    setQuickOpen(false);
  }, [hubId]);

  useEffect(() => {
    recordMruSession(activeId);
  }, [activeId]);

  // 活跃会话归零或已被移除时，窄屏面板视图立即复位为列表，防止三栏全 inert 白屏死锁。
  useEffect(() => {
    if (!hasActiveSession && view === "panel") {
      setNarrowView("list");
    }
  }, [hasActiveSession, view]);

  useEffect(() => {
    if (narrow || hydratedPanelRef.current || !activeId) return;
    hydratedPanelRef.current = true;
    const state = useMesh.getState();
    if (panelExpandedPref && state.panels[activeId] === undefined) {
      useMesh.setState((s) => ({
        panels: { ...s.panels, [activeId]: { open: true, tab: "files" } },
      }));
    }
  }, [narrow, hubId, activeId, panelExpandedPref]);

  useEffect(() => {
    return registerBackHandler(() => {
      const isNarrow = narrowRef.current;
      const s = useMesh.getState();
      if (s.mode === "settings") {
        useMesh.setState({ mode: "chat", narrowView: isNarrow ? "list" : s.narrowView });
        return true;
      }
      if (isNarrow && s.narrowView === "panel") {
        setNarrowView(s.activeId && sessionById(s.sessions, s.activeId) ? "chat" : "list");
        return true;
      }
      if (isNarrow && s.narrowView === "chat") {
        const cur = s.activeId ? sessionById(s.sessions, s.activeId) : undefined;
        if (cur?.parent_id && sessionById(s.sessions, cur.parent_id)) {
          selectSession(cur.parent_id);
          return true;
        }
        setNarrowView("list");
        return true;
      }
      return false;
    }, BACK_PRIORITY.shell);
  }, []);

  useModalBack(() => openLightbox(null), lightbox !== null, BACK_PRIORITY.lightbox);
  useModalBack(() => setQuickOpen(false), quickOpen);

  useEffect(
    () => () => {
      if (sideRafRef.current !== null) {
        window.cancelAnimationFrame(sideRafRef.current);
        sideRafRef.current = null;
      }
      if (panelRafRef.current !== null) {
        window.cancelAnimationFrame(panelRafRef.current);
        panelRafRef.current = null;
      }
    },
    [],
  );

  useLayoutEffect(() => {
    const el = appRef.current;
    if (!el) return;
    el.style.setProperty("--panel-min-w", `${SIZE.panel.min}px`);
    el.style.setProperty("--main-min-w", `${MAIN_SAFE_MIN_WIDTH}px`);
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.repeat || isNativeImeEvent(e)) return;
      const isMacPlatform = capabilities().platform === "macos";
      const mod = isMacPlatform ? e.metaKey && !e.ctrlKey : e.ctrlKey;
      const key = e.key.toLowerCase();
      const s = useMesh.getState();
      const hasFullscreenOverlay = () =>
        Boolean(document.querySelector("[data-fullscreen-overlay]"));
      const hasModalDialog = () => Boolean(document.querySelector('[role="dialog"]'));
      const hasPopover = () => Boolean(document.querySelector("[data-mesh-popover]"));

      // Ctrl+Tab 在最近两个会话间快速乒乓切回（Mac 与其他平台均用物理 Ctrl+Tab，避免冲突系统 Cmd+Tab）。
      if (e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && e.key === "Tab") {
        if (
          s.dialog ||
          s.lightbox ||
          quickOpen ||
          hasFullscreenOverlay() ||
          hasModalDialog() ||
          hasPopover()
        ) {
          return;
        }
        const targetId = getPingPongTarget(s.sessions, s.activeId);
        if (!targetId) return;
        e.preventDefault();
        selectSession(targetId);
        return;
      }

      // Mod+K 唤出 / 关闭会话快切面板（全屏预览、浮层或其他模态弹窗打开时阻断）。
      if (mod && !e.shiftKey && !e.altKey && key === "k") {
        if (
          s.dialog ||
          s.lightbox ||
          hasFullscreenOverlay() ||
          (!quickOpen && (hasModalDialog() || hasPopover()))
        ) {
          return;
        }
        e.preventDefault();
        setQuickOpen((v) => !v);
        return;
      }

      if (quickOpen || hasModalDialog() || hasFullscreenOverlay() || hasPopover()) return;

      // Mod+Shift+J 一键跳到下一待处理会话。
      if (mod && e.shiftKey && !e.altKey && key === "j") {
        const next = getNextTriageSession(s.sessions, s.activeId);
        if (!next) return;
        e.preventDefault();
        selectSession(next.session.id);
        return;
      }

      // Mod+Alt+E 切换桌面端右侧工作区最大化 / 还原（优先匹配物理键位 KeyE，兼容 macOS Option+E 死键）。
      // Windows/Linux 的 AltGr+E 会同时置 ctrlKey + altKey（或 AltGraph），必须放行给欧洲键盘输入 €。
      const isAltGraph =
        (typeof e.getModifierState === "function" && e.getModifierState("AltGraph")) ||
        (!isMacPlatform && e.ctrlKey && e.altKey);
      const isKeyE = e.code === "KeyE" || key === "e";
      if (
        mod &&
        e.altKey &&
        !isAltGraph &&
        !e.shiftKey &&
        isKeyE &&
        !narrow &&
        s.mode === "chat" &&
        s.activeId
      ) {
        e.preventDefault();
        togglePanelMaximized(s.activeId);
        return;
      }

      if (!mod || e.shiftKey || e.altKey) return;
      if (key === "n" && s.hubId && isInteractive(s) && !s.dialog && !s.lightbox) {
        e.preventDefault();
        openNewChat();
      } else if (key === "b" && !narrow && !isEditableTarget(e.target)) {
        e.preventDefault();
        setCollapsed((v) => !v);
      } else if (key === "," && !s.dialog && !s.lightbox) {
        e.preventDefault();
        openSettings();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [narrow, quickOpen]);

  const panelLayoutOpen = !narrow && mode === "chat" && panelOpen;
  const panelLayoutMax = panelLayoutOpen && panelMaximized;
  const effectiveView = !hasActiveSession && view === "panel" ? "list" : view;
  const panelActive = narrow ? effectiveView === "panel" : panelLayoutOpen;
  const modalOpen = dialog !== null || lightbox !== null || quickOpen;
  const browserOverlayOpen = modalOpen || mode !== "chat";
  const panelShown = !modalOpen && panelActive;

  useEffect(() => {
    if (!browserOverlayOpen) return;
    pushNativeBrowserOverlay();
    return () => {
      popNativeBrowserOverlay();
    };
  }, [browserOverlayOpen]);
  const sideActive = narrow ? effectiveView === "list" : !sideCollapsed;
  const sideShown = !modalOpen && sideActive;
  const mainShown = !modalOpen && !panelLayoutMax && (!narrow || effectiveView === "chat");

  // 跨断点或隐藏分栏时取消在途 rAF，防止旧尺寸写入隐藏元素。
  useEffect(() => {
    if (narrow || sideCollapsed) {
      if (sideRafRef.current !== null) {
        window.cancelAnimationFrame(sideRafRef.current);
        sideRafRef.current = null;
      }
      appRef.current?.style.removeProperty("--side-w");
    }
  }, [narrow, sideCollapsed]);

  useEffect(() => {
    if (narrow || !panelLayoutOpen || panelLayoutMax) {
      if (panelRafRef.current !== null) {
        window.cancelAnimationFrame(panelRafRef.current);
        panelRafRef.current = null;
      }
      appRef.current?.style.removeProperty("--panel-w");
    }
  }, [narrow, panelLayoutOpen, panelLayoutMax]);

  const dragSide = useDragSize({
    axis: "x",
    sign: 1,
    disabled: narrow || sideCollapsed,
    get: () => usePrefs.getState().sideWidth,
    apply: (w) => {
      sidePendingRef.current = clamp(Math.round(w), SIZE.side.min, SIZE.side.max);
      if (sideRafRef.current !== null) return;
      sideRafRef.current = window.requestAnimationFrame(() => {
        sideRafRef.current = null;
        appRef.current?.style.setProperty("--side-w", `${sidePendingRef.current}px`);
      });
    },
    commit: (w) => {
      if (sideRafRef.current !== null) {
        window.cancelAnimationFrame(sideRafRef.current);
        sideRafRef.current = null;
      }
      const next = clamp(Math.round(w), SIZE.side.min, SIZE.side.max);
      document.documentElement.style.setProperty("--side-w", `${next}px`);
      appRef.current?.style.removeProperty("--side-w");
      setPrefs({ sideWidth: next });
    },
  });
  const dragPanel = useDragSize({
    axis: "x",
    sign: -1,
    disabled: narrow || !panelLayoutOpen || panelLayoutMax,
    get: () => {
      const actual = panelRef.current?.getBoundingClientRect().width ?? 0;
      const outerWidth = Math.round(actual) + 8;
      return actual > 0 && outerWidth >= SIZE.panel.min
        ? outerWidth
        : usePrefs.getState().panelWidth;
    },
    apply: (w) => {
      const sideW = sideCollapsed ? 0 : usePrefs.getState().sideWidth;
      const max = Math.min(
        PANEL_WIDTH_MAX,
        Math.max(SIZE.panel.min, window.innerWidth - sideW - MAIN_SAFE_MIN_WIDTH),
      );
      panelPendingRef.current = clamp(Math.round(w), SIZE.panel.min, max);
      if (panelRafRef.current !== null) return;
      panelRafRef.current = window.requestAnimationFrame(() => {
        panelRafRef.current = null;
        appRef.current?.style.setProperty("--panel-w", `${panelPendingRef.current}px`);
      });
    },
    commit: (w) => {
      if (panelRafRef.current !== null) {
        window.cancelAnimationFrame(panelRafRef.current);
        panelRafRef.current = null;
      }
      const sideW = sideCollapsed ? 0 : usePrefs.getState().sideWidth;
      const max = Math.min(
        PANEL_WIDTH_MAX,
        Math.max(SIZE.panel.min, window.innerWidth - sideW - MAIN_SAFE_MIN_WIDTH),
      );
      const next = clamp(Math.round(w), SIZE.panel.min, max);
      document.documentElement.style.setProperty("--panel-w", `${next}px`);
      appRef.current?.style.removeProperty("--panel-w");
      setPrefs({ panelWidth: next });
    },
  });

  // 折叠侧栏、最大化工作区或窄屏切页置 inert 时移出焦点；点击展开侧栏卸载按钮后将焦点落回侧栏。
  useLayoutEffect(() => {
    if (modalOpen) return;
    const active = document.activeElement;
    if (pendingExpandFocusRef.current && !sideCollapsed && sideShown) {
      pendingExpandFocusRef.current = false;
      focusRegion(sideRef.current, 'button[aria-label*="收起侧栏"], button[title*="收起侧栏"]');
      return;
    }
    if (pendingCollapseFocusRef.current && sideCollapsed && mainShown) {
      pendingCollapseFocusRef.current = false;
      focusRegion(mainRef.current, 'button[aria-label*="展开侧栏"], button[title*="展开侧栏"]');
      return;
    }
    if (active && active !== document.body) {
      if (!sideShown && sideRef.current?.contains(active)) {
        if (mainShown) {
          focusRegion(
            mainRef.current,
            !narrow ? 'button[aria-label*="展开侧栏"], button[title*="展开侧栏"]' : undefined,
          );
        } else if (panelShown) {
          focusRegion(panelRef.current);
        }
      } else if (!mainShown && mainRef.current?.contains(active)) {
        if (panelShown) {
          focusRegion(panelRef.current, 'button[aria-label*="还原"], button[title*="还原"]');
        } else if (sideShown) {
          focusRegion(sideRef.current);
        }
      } else if (!panelShown && panelRef.current?.contains(active)) {
        if (mainShown) focusRegion(mainRef.current);
        else if (sideShown) focusRegion(sideRef.current);
      }
    }
  }, [modalOpen, sideShown, mainShown, panelShown, sideCollapsed, narrow]);

  const handleCollapse = useCallback(() => {
    if (sideRef.current?.contains(document.activeElement)) {
      pendingCollapseFocusRef.current = true;
    }
    setCollapsed(true);
  }, []);

  const handleExpand = useCallback(() => {
    if (mainRef.current?.contains(document.activeElement)) {
      pendingExpandFocusRef.current = true;
    }
    setCollapsed(false);
  }, []);

  const platform = capabilities().platform;
  const isMac = platform === "macos";
  const panelMount = narrow
    ? (hasActiveSession && panelOpen) || effectiveView === "panel"
    : panelLayoutOpen;

  const closeQuickSwitcher = useCallback(() => setQuickOpen(false), []);
  return (
    <div
      ref={appRef}
      className={styles.app}
      data-platform={platform}
      data-narrow={narrow || undefined}
      data-view={narrow ? effectiveView : undefined}
      data-collapsed={sideCollapsed || undefined}
      data-panel={panelLayoutOpen || undefined}
      data-panel-max={panelLayoutMax || undefined}
    >
      {isMac ? (
        <div className={styles.macDragBar} data-tauri-drag-region aria-hidden="true" />
      ) : null}
      {narrow ? (
        <div className={styles.narrowBanners} inert={modalOpen}>
          <ConnBanner />
          <UpdateBanner />
        </div>
      ) : null}
      <div className={styles.stage}>
        <aside ref={sideRef} tabIndex={-1} className={styles.side} inert={!sideShown}>
          <div className={styles.sideIn}>
            <Sidebar narrow={narrow} active={sideShown} onCollapse={handleCollapse} />
          </div>
          <div
            className={styles.sideDrag}
            title="拖动调整宽度，双击还原"
            onPointerDown={dragSide}
            onDoubleClick={() => setPrefs({ sideWidth: SIZE.side.def })}
          />
        </aside>
        <main ref={mainRef} tabIndex={-1} className={styles.main} inert={!mainShown}>
          {narrow ? null : (
            <>
              <ConnBanner />
              <UpdateBanner />
            </>
          )}
          <div key={mode} className={styles.stageEnter}>
            {mode === "settings" ? (
              <ErrorBoundary
                onReset={() =>
                  useMesh.setState({ mode: "chat", settingsPage: null, narrowView: "list" })
                }
              >
                <Suspense fallback={null}>
                  <SettingsView narrow={narrow} collapsed={sideCollapsed} onExpand={handleExpand} />
                </Suspense>
              </ErrorBoundary>
            ) : (
              <ErrorBoundary
                key={`chat:${hubId ?? "none"}:${activeId ?? "none"}`}
                onReset={() =>
                  useMesh.setState((s) => {
                    const nextTimelines = { ...s.timelines };
                    if (s.activeId) delete nextTimelines[s.activeId];
                    return {
                      activeId: null,
                      newChat: null,
                      narrowView: "list",
                      timelines: nextTimelines,
                    };
                  })
                }
              >
                <ChatView narrow={narrow} collapsed={sideCollapsed} onExpand={handleExpand} />
              </ErrorBoundary>
            )}
          </div>
        </main>
        <aside
          ref={panelRef}
          tabIndex={-1}
          className={styles.panel}
          data-workspace-panel="true"
          inert={!panelShown}
        >
          <div
            className={styles.panelDrag}
            title="拖动调整宽度，双击还原"
            onPointerDown={dragPanel}
            onDoubleClick={() => setPrefs({ panelWidth: SIZE.panel.def })}
          />
          <div className={styles.panelIn}>
            <ErrorBoundary
              onReset={() => {
                setNarrowView("chat");
                useMesh.setState((s) => {
                  if (!s.activeId) return s;
                  const existing = s.panels[s.activeId];
                  if (!existing?.open) return s;
                  return {
                    panels: { ...s.panels, [s.activeId]: { ...existing, open: false } },
                  };
                });
              }}
            >
              {panelMount ? (
                <Suspense fallback={null}>
                  <Workspace narrow={narrow} />
                </Suspense>
              ) : null}
            </ErrorBoundary>
          </div>
        </aside>
      </div>
      <QuickSwitcher open={quickOpen} onClose={closeQuickSwitcher} />
      <ErrorBoundary onReset={closeDialog}>
        <Dialogs />
      </ErrorBoundary>
      <StoreToasts />
      {lightbox ? (
        <Lightbox
          src={lightbox}
          onClose={() => openLightbox(null)}
          onDownload={
            lightbox.startsWith("data:image/")
              ? () => {
                  const match = /^data:(image\/[a-zA-Z0-9.+-]+);base64,(.+)$/.exec(lightbox);
                  if (!match?.[1] || !match[2]) return;
                  const mimeType = match[1];
                  const ext =
                    mimeType.split("/")[1]?.replace("jpeg", "jpg").replace("svg+xml", "svg") ||
                    "png";
                  void downloadFile({
                    fileName: `image-${Date.now()}.${ext}`,
                    mimeType,
                    base64: match[2],
                  });
                }
              : undefined
          }
        />
      ) : null}
    </div>
  );
}
