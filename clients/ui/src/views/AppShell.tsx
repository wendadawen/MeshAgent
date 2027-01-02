// 应用骨架：宽屏「侧栏 + 主区 + 右侧工作区」三栏，窄屏三页滑动切换；全局快捷键与拖动调宽。

import { lazy, Suspense, useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { Icon } from "../components/Icon";
import { Lightbox, Toasts } from "../components/overlays";
import { goBack } from "../state/actions";
import { BACK_PRIORITY, registerBackHandler } from "../state/back";
import { pruneCodeReaderHubs } from "../state/codeReader";
import {
  capabilities,
  getWindowFullScreen,
  isWindowFullScreen,
  subscribeWindowFullScreen,
} from "../state/connection";
import { popNativeBrowserOverlay, pushNativeBrowserOverlay } from "../state/desktopBrowser";
import { downloadFile } from "../state/downloads";
import { PANEL_WIDTH_MAX, SIZE, usePrefs } from "../state/prefs";
import { sessionById } from "../state/sessionIndex";
import { recordVisit, resetTrail } from "../state/sessionTrail";
import { dismissToast, useMesh } from "../state/store";
import { recordMruSession, resetMruSessions } from "../state/triage";
import { closeDialog, openLightbox, setNarrowView } from "../state/ui";
import { ChatView } from "./chat/ChatView";
import { ConnBanner, UpdateBanner } from "./UpdateBanner";
import { Dialogs } from "./dialogs/AddHubDialog";
import { clamp, useDragSize, useModalBack, useNarrow } from "./hooks";
import { QuickSwitcher } from "./sidebar/QuickSwitcher";
import { Sidebar } from "./sidebar/Sidebar";
import { useSwipeNav } from "./useSwipeNav";
import { useShellShortcuts } from "./useShellShortcuts";
import { QuickFileOpen } from "./workspace/QuickFileOpen";
import styles from "./AppShell.module.css";

const SettingsView = lazy(() =>
  import("./settings/SettingsView").then((m) => ({ default: m.SettingsView })),
);
const Workspace = lazy(() =>
  import("./workspace/Workspace").then((m) => ({ default: m.Workspace })),
);

const MAIN_SAFE_MIN_WIDTH = 300;
const IMAGE_DATA_URL_RE = /^data:(image\/[a-zA-Z0-9.+-]+)(?:;[^,;]+)*;base64,([\s\S]+)$/i;
const IMAGE_MIME_EXTENSIONS: Readonly<Record<string, string>> = {
  "image/png": "png",
  "image/jpeg": "jpg",
  "image/jpg": "jpg",
  "image/gif": "gif",
  "image/webp": "webp",
  "image/avif": "avif",
  "image/bmp": "bmp",
  "image/svg+xml": "svg",
  "image/x-icon": "ico",
  "image/vnd.microsoft.icon": "ico",
  "image/tiff": "tiff",
};

/** 解析 base64 图片 data URL（支持可选 MIME 参数）并按显式映射表给出安全扩展名。 */
export function parseImageDataUrl(
  src: string,
): { mimeType: string; ext: string; base64: string } | null {
  const match = IMAGE_DATA_URL_RE.exec(src);
  const rawMime = match?.[1];
  const base64 = match?.[2]?.trim();
  if (!rawMime || !base64) return null;
  const mimeType = rawMime.toLowerCase();
  const ext = IMAGE_MIME_EXTENSIONS[mimeType] ?? "bin";
  return { mimeType, ext, base64 };
}

const FOCUSABLE_SELECTOR =
  'button:not([disabled]):not([tabindex="-1"]), a[href], input:not([disabled]):not([type="hidden"]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

function tryFocus(el: HTMLElement | null): boolean {
  if (!el || el.hasAttribute("disabled")) return false;
  el.focus({ preventScroll: true });
  return document.activeElement === el;
}

function focusRegion(container: HTMLElement | null, preferredSelector?: string) {
  if (!container) return;
  // 仅在真实键盘导航模式下将焦点落到区域内具体按钮；鼠标/触屏切页只将焦点安全移出 inert 子树至容器，避免左上角按钮无故被程序化聚焦。
  if (document.documentElement.dataset.kbFocus === "1") {
    if (preferredSelector) {
      for (const preferred of container.querySelectorAll<HTMLElement>(preferredSelector)) {
        if (tryFocus(preferred)) return;
      }
    }
    for (const candidate of container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)) {
      if (tryFocus(candidate)) return;
    }
  }
  container.focus({ preventScroll: true });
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
  const [quickFileOpen, setQuickFileOpen] = useState(false);
  const appRef = useRef<HTMLDivElement | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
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
  const settingsPage = useMesh((s) => s.settingsPage);
  const view = useMesh((s) => s.narrowView);
  const dialog = useMesh((s) => s.dialog);
  const panelOpen = useMesh((s) => (s.activeId ? (s.panels[s.activeId]?.open ?? false) : false));
  const lightbox = useMesh((s) => s.lightbox);
  const setPrefs = usePrefs((s) => s.set);
  const sideCollapsed = !narrow && collapsed;
  const setCollapsed = useCallback(
    (next: boolean | ((v: boolean) => boolean)) => {
      const cur = usePrefs.getState().sideCollapsed;
      setPrefs({ sideCollapsed: typeof next === "function" ? next(cur) : next });
    },
    [setPrefs],
  );

  useEffect(() => {
    resetMruSessions();
    resetTrail();
    if (hubId) pruneCodeReaderHubs(hubId);
    hydratedPanelRef.current = false;
    setQuickOpen(false);
    setQuickFileOpen(false);
  }, [hubId]);

  useEffect(() => {
    recordMruSession(activeId);
    recordVisit(activeId);
    setQuickFileOpen(false);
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
      if (!isNarrow || s.narrowView === "list") return false;
      goBack();
      return true;
    }, BACK_PRIORITY.shell);
  }, []);

  useModalBack(() => openLightbox(null), lightbox !== null, BACK_PRIORITY.lightbox);
  useModalBack(() => setQuickOpen(false), quickOpen);
  useModalBack(() => setQuickFileOpen(false), quickFileOpen);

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

  useShellShortcuts({
    narrow,
    quickOpen,
    quickFileOpen,
    setQuickOpen,
    setQuickFileOpen,
    setCollapsed,
  });

  const panelLayoutOpen = !narrow && mode === "chat" && panelOpen;
  const panelLayoutMax = panelLayoutOpen && panelMaximized;
  const settingsDesktop = !narrow && mode === "settings";
  const effectiveView = !hasActiveSession && view === "panel" ? "list" : view;
  const panelActive = narrow ? effectiveView === "panel" : panelLayoutOpen;
  const modalOpen = dialog !== null || lightbox !== null || quickOpen || quickFileOpen;
  // 桥接就绪前平台未知，按渲染时的值绑定。
  const platform = capabilities().platform;
  useSwipeNav(stageRef, appRef, { narrow, trackpad: platform === "macos", disabled: modalOpen });
  const browserOverlayOpen = modalOpen || mode !== "chat";
  const panelShown = !modalOpen && panelActive;

  useEffect(() => {
    if (!browserOverlayOpen) return;
    pushNativeBrowserOverlay();
    return () => {
      popNativeBrowserOverlay();
    };
  }, [browserOverlayOpen]);
  const sideActive = narrow ? effectiveView === "list" : !sideCollapsed && !settingsDesktop;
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
    disabled: narrow || sideCollapsed || settingsDesktop,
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

  const [fullScreen, setFullScreen] = useState(getWindowFullScreen);

  useEffect(() => {
    let active = true;
    setFullScreen(getWindowFullScreen());
    void isWindowFullScreen().then((value) => {
      if (active) setFullScreen(Boolean(value));
    });
    const off = subscribeWindowFullScreen((value) => {
      setFullScreen(Boolean(value));
    });
    return () => {
      active = false;
      off();
    };
  }, []);

  const panelMount = narrow
    ? (hasActiveSession && panelOpen) || effectiveView === "panel"
    : panelLayoutOpen;

  const closeQuickSwitcher = useCallback(() => setQuickOpen(false), []);
  const closeQuickFileOpen = useCallback(() => setQuickFileOpen(false), []);
  const prevLightboxRef = useRef<string | null>(null);
  const lightboxSeqRef = useRef(0);
  if (prevLightboxRef.current !== lightbox) {
    prevLightboxRef.current = lightbox;
    if (lightbox) lightboxSeqRef.current += 1;
  }
  const lightboxDownload = lightbox ? parseImageDataUrl(lightbox) : null;
  return (
    <div
      ref={appRef}
      className={styles.app}
      data-platform={platform}
      data-fullscreen={fullScreen || undefined}
      data-narrow={narrow || undefined}
      data-view={narrow ? effectiveView : undefined}
      data-settings={settingsDesktop || undefined}
      data-collapsed={sideCollapsed || undefined}
      data-panel={panelLayoutOpen || undefined}
      data-panel-max={panelLayoutMax || undefined}
    >
      {narrow ? (
        <div className={styles.narrowBanners} inert={modalOpen}>
          <ConnBanner />
          <UpdateBanner />
        </div>
      ) : null}
      <div ref={stageRef} className={styles.stage}>
        <span className={styles.cue} aria-hidden="true">
          <Icon name="back" size={22} />
        </span>
        <aside ref={sideRef} tabIndex={-1} className={styles.side} inert={!sideShown}>
          <div className={styles.sideIn}>
            <ErrorBoundary key={`side:${hubId ?? "none"}`}>
              <Sidebar narrow={narrow} active={sideShown} onCollapse={handleCollapse} />
            </ErrorBoundary>
          </div>
        </aside>
        <div
          className={styles.sideDrag}
          title="拖动调整宽度，双击还原"
          onPointerDown={dragSide}
          onDoubleClick={() => setPrefs({ sideWidth: SIZE.side.def })}
        />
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
                key={`settings:${hubId ?? "none"}`}
                resetKey={settingsPage ?? "none"}
                onReset={() =>
                  useMesh.setState({ mode: "chat", settingsPage: null, narrowView: "list" })
                }
              >
                <Suspense fallback={null}>
                  <SettingsView narrow={narrow} />
                </Suspense>
              </ErrorBoundary>
            ) : (
              <ErrorBoundary
                key={`chat:${hubId ?? "none"}`}
                resetKey={activeId ?? "none"}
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
        <div
          className={styles.panelDrag}
          title="拖动调整宽度，双击还原"
          onPointerDown={dragPanel}
          onDoubleClick={() => setPrefs({ panelWidth: SIZE.panel.def })}
        />
        <aside
          ref={panelRef}
          tabIndex={-1}
          className={styles.panel}
          data-workspace-panel="true"
          inert={!panelShown}
        >
          <div className={styles.panelIn}>
            <ErrorBoundary
              key={`ws:${hubId ?? "none"}`}
              resetKey={activeId ?? "none"}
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
      <ErrorBoundary
        key={`quick-switch:${hubId ?? "none"}`}
        resetKey={quickOpen ? "1" : "0"}
        onReset={closeQuickSwitcher}
      >
        <QuickSwitcher open={quickOpen} onClose={closeQuickSwitcher} />
      </ErrorBoundary>
      <ErrorBoundary
        key={`quick-file:${hubId ?? "none"}`}
        resetKey={`${activeId ?? "none"}:${quickFileOpen ? "1" : "0"}`}
        onReset={closeQuickFileOpen}
      >
        <QuickFileOpen
          open={quickFileOpen}
          sessionId={activeId}
          hubId={hubId}
          onClose={closeQuickFileOpen}
        />
      </ErrorBoundary>
      <ErrorBoundary
        key="dialog"
        resetKey={dialog ? `${dialog.kind}:${Boolean(dialog.scan)}` : "none"}
        onReset={closeDialog}
      >
        <Dialogs />
      </ErrorBoundary>
      <StoreToasts />
      {lightbox ? (
        <ErrorBoundary
          key="lightbox"
          resetKey={lightboxSeqRef.current}
          onReset={() => openLightbox(null)}
        >
          <Lightbox
            src={lightbox}
            onClose={() => openLightbox(null)}
            onDownload={
              lightboxDownload
                ? () => {
                    void downloadFile({
                      fileName: `image-${Date.now()}.${lightboxDownload.ext}`,
                      mimeType: lightboxDownload.mimeType,
                      base64: lightboxDownload.base64,
                    });
                  }
                : undefined
            }
          />
        </ErrorBoundary>
      ) : null}
    </div>
  );
}
