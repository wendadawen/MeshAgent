// 应用骨架：宽屏「侧栏 + 主区 + 右侧工作区」三栏，窄屏三页滑动切换；全局快捷键与拖动调宽。

import { lazy, Suspense, useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { isNativeImeEvent } from "../components/keys";
import { Lightbox, Toasts } from "../components/overlays";
import { openNewChat, selectSession } from "../state/actions";
import { BACK_PRIORITY, registerBackHandler } from "../state/back";
import { capabilities } from "../state/connection";
import { downloadFile } from "../state/downloads";
import { SIZE, usePrefs } from "../state/prefs";
import { isInteractive } from "../state/reconnectGrace";
import { sessionById } from "../state/sessionIndex";
import { dismissToast, useMesh } from "../state/store";
import {
  getNextTriageSession,
  getPingPongTarget,
  recordMruSession,
  resetMruSessions,
} from "../state/triage";
import { closeDialog, openLightbox, setNarrowView, togglePanelMaximized } from "../state/ui";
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
  const panelRef = useRef<HTMLElement | null>(null);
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
        panels: { ...s.panels, [activeId]: { open: true, tab: "files", tabs: [] } },
      }));
    }
  }, [narrow, hubId, activeId, panelExpandedPref]);

  useEffect(() => {
    return registerBackHandler(() => {
      const isNarrow = narrowRef.current;
      const s = useMesh.getState();
      if (isNarrow && s.narrowView === "panel") {
        setNarrowView(s.activeId && sessionById(s.sessions, s.activeId) ? "chat" : "list");
        return true;
      }
      if (s.mode === "settings") {
        useMesh.setState({ mode: "chat", narrowView: isNarrow ? "list" : s.narrowView });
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

  useModalBack(() => openLightbox(null), lightbox !== null);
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
      if (e.defaultPrevented || isNativeImeEvent(e)) return;
      const mod = capabilities().platform === "macos" ? e.metaKey && !e.ctrlKey : e.ctrlKey;
      const key = e.key.toLowerCase();
      const s = useMesh.getState();
      const hasFullscreenOverlay = () =>
        Boolean(document.querySelector("[data-fullscreen-overlay]"));
      const hasModalDialog = () => Boolean(document.querySelector('[role="dialog"]'));

      // Ctrl+Tab 在最近两个会话间快速乒乓切回（Mac 与其他平台均用物理 Ctrl+Tab，避免冲突系统 Cmd+Tab）。
      if (e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && e.key === "Tab") {
        if (s.dialog || s.lightbox || quickOpen || hasFullscreenOverlay() || hasModalDialog()) {
          return;
        }
        const targetId = getPingPongTarget(s.sessions, s.activeId);
        if (!targetId) return;
        e.preventDefault();
        selectSession(targetId);
        return;
      }

      // Mod+K 唤出 / 关闭会话快切面板（全屏预览或其他模态弹窗打开时阻断）。
      if (mod && !e.shiftKey && !e.altKey && key === "k") {
        if (s.dialog || s.lightbox || hasFullscreenOverlay() || (!quickOpen && hasModalDialog())) {
          return;
        }
        e.preventDefault();
        setQuickOpen((v) => !v);
        return;
      }

      if (quickOpen || hasModalDialog() || hasFullscreenOverlay()) return;

      // Mod+Shift+J 一键跳到下一待处理会话。
      if (mod && e.shiftKey && !e.altKey && key === "j") {
        const next = getNextTriageSession(s.sessions, s.activeId);
        if (!next) return;
        e.preventDefault();
        selectSession(next.session.id);
        return;
      }

      // Mod+Alt+E 切换桌面端右侧工作区最大化 / 还原（优先匹配物理键位 KeyE，兼容 macOS Option+E 死键）。
      const isKeyE = e.code === "KeyE" || key === "e";
      if (mod && e.altKey && !e.shiftKey && isKeyE && !narrow && s.activeId) {
        e.preventDefault();
        togglePanelMaximized(s.activeId);
        return;
      }

      if (!mod || e.shiftKey || e.altKey) return;
      if (key === "n" && s.hubId && isInteractive(s) && !s.dialog && !s.lightbox) {
        e.preventDefault();
        openNewChat();
      } else if (key === "b" && !narrow) {
        e.preventDefault();
        setCollapsed((v) => !v);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [narrow, quickOpen]);

  const dragSide = useDragSize({
    axis: "x",
    sign: 1,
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
    get: () => {
      const actual = panelRef.current?.getBoundingClientRect().width ?? 0;
      const outerWidth = Math.round(actual) + 8;
      return actual > 0 && outerWidth >= SIZE.panel.min
        ? outerWidth
        : usePrefs.getState().panelWidth;
    },
    apply: (w) => {
      const sideW = sideCollapsed ? 0 : usePrefs.getState().sideWidth;
      const max = Math.max(SIZE.panel.min, window.innerWidth - sideW - MAIN_SAFE_MIN_WIDTH);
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
      const max = Math.max(SIZE.panel.min, window.innerWidth - sideW - MAIN_SAFE_MIN_WIDTH);
      const next = clamp(Math.round(w), SIZE.panel.min, max);
      document.documentElement.style.setProperty("--panel-w", `${next}px`);
      appRef.current?.style.removeProperty("--panel-w");
      setPrefs({ panelWidth: next });
    },
  });

  const modalOpen = dialog !== null || lightbox !== null || quickOpen;
  const platform = capabilities().platform;
  const isMac = platform === "macos";
  const effectiveView = !hasActiveSession && view === "panel" ? "list" : view;
  const panelLayoutOpen = !narrow && mode === "chat" && panelOpen;
  const panelLayoutMax = panelLayoutOpen && panelMaximized;
  const panelActive = narrow ? effectiveView === "panel" : panelLayoutOpen;
  const panelMount = narrow
    ? (hasActiveSession && panelOpen) || effectiveView === "panel"
    : panelLayoutOpen;
  const panelShown = !modalOpen && panelActive;
  const sideActive = narrow ? effectiveView === "list" : !sideCollapsed;
  const sideShown = !modalOpen && sideActive;
  const mainShown = !modalOpen && !panelLayoutMax && (!narrow || effectiveView === "chat");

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
        <aside className={styles.side} inert={!sideShown}>
          <div className={styles.sideIn}>
            <Sidebar narrow={narrow} active={sideShown} onCollapse={() => setCollapsed(true)} />
          </div>
          <div
            className={styles.sideDrag}
            title="拖动调整宽度，双击还原"
            onPointerDown={dragSide}
            onDoubleClick={() => setPrefs({ sideWidth: SIZE.side.def })}
          />
        </aside>
        <main className={styles.main} inert={!mainShown}>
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
                  <SettingsView
                    narrow={narrow}
                    collapsed={sideCollapsed}
                    onExpand={() => setCollapsed(false)}
                  />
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
                <ChatView
                  narrow={narrow}
                  collapsed={sideCollapsed}
                  onExpand={() => setCollapsed(false)}
                />
              </ErrorBoundary>
            )}
          </div>
        </main>
        <aside
          ref={panelRef}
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
