// 应用骨架：宽屏「侧栏 + 主区 + 右侧工作区」三栏，窄屏三页滑动切换；全局快捷键与拖动调宽。

import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { isNativeImeEvent } from "../components/keys";
import { Lightbox, Toasts } from "../components/overlays";
import { openNewChat } from "../state/actions";
import { registerBackHandler } from "../state/back";
import { capabilities } from "../state/connection";
import { downloadFile } from "../state/downloads";
import { SIZE, usePrefs } from "../state/prefs";
import { dismissToast, useMesh } from "../state/store";
import { closeDialog, openLightbox, setNarrowView } from "../state/ui";
import { ChatView } from "./chat/ChatView";
import { ConnBanner } from "./ConnBanner";
import { UpdateBanner } from "./UpdateBanner";
import { Dialogs } from "./dialogs/AddHubDialog";
import { clamp, useDragSize, useModalBack, useNarrow } from "./hooks";
import { Sidebar } from "./sidebar/Sidebar";
import styles from "./AppShell.module.css";

const SettingsView = lazy(() =>
  import("./settings/SettingsView").then((m) => ({ default: m.SettingsView })),
);
const Workspace = lazy(() =>
  import("./workspace/Workspace").then((m) => ({ default: m.Workspace })),
);

function StoreToasts() {
  const toasts = useMesh((s) => s.toasts);
  return <Toasts items={toasts} onClose={dismissToast} />;
}

export function AppShell() {
  const narrow = useNarrow();
  const [collapsed, setCollapsed] = useState(false);
  const appRef = useRef<HTMLDivElement | null>(null);
  const panelRef = useRef<HTMLElement | null>(null);
  const sideRafRef = useRef<number | null>(null);
  const panelRafRef = useRef<number | null>(null);
  const sidePendingRef = useRef(0);
  const panelPendingRef = useRef(0);
  const hubId = useMesh((s) => s.hubId);
  const mode = useMesh((s) => s.mode);
  const view = useMesh((s) => s.narrowView);
  const dialog = useMesh((s) => s.dialog);
  const panelOpen = useMesh((s) => (s.activeId ? (s.panels[s.activeId]?.open ?? false) : false));
  const lightbox = useMesh((s) => s.lightbox);
  const setPrefs = usePrefs((s) => s.set);
  const sideCollapsed = !narrow && collapsed;

  useEffect(() => {
    return registerBackHandler(() => {
      const s = useMesh.getState();
      if (narrow && s.narrowView === "panel") {
        setNarrowView("chat");
        return true;
      }
      if (s.mode === "settings") {
        useMesh.setState({ mode: "chat", narrowView: narrow ? "list" : s.narrowView });
        return true;
      }
      if (narrow && s.narrowView === "chat") {
        setNarrowView("list");
        return true;
      }
      return false;
    });
  }, [narrow]);

  useModalBack(() => openLightbox(null), lightbox !== null);

  useEffect(
    () => () => {
      if (sideRafRef.current !== null) window.cancelAnimationFrame(sideRafRef.current);
      if (panelRafRef.current !== null) window.cancelAnimationFrame(panelRafRef.current);
    },
    [],
  );

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const mod = capabilities().platform === "macos" ? e.metaKey && !e.ctrlKey : e.ctrlKey;
      if (!mod || e.shiftKey || e.altKey || e.defaultPrevented || isNativeImeEvent(e)) return;
      if (document.querySelector('[role="dialog"], [data-fullscreen-overlay]')) return;
      const key = e.key.toLowerCase();
      const s = useMesh.getState();
      if (
        key === "n" &&
        s.hubId &&
        s.connection.state === "connected" &&
        !s.dialog &&
        !s.lightbox
      ) {
        e.preventDefault();
        openNewChat();
      } else if (key === "b" && !narrow) {
        e.preventDefault();
        setCollapsed((v) => !v);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [narrow]);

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
      appRef.current?.style.removeProperty("--side-w");
      setPrefs({ sideWidth: next });
    },
  });
  const dragPanel = useDragSize({
    axis: "x",
    sign: -1,
    get: () => {
      const actual = panelRef.current?.getBoundingClientRect().width ?? 0;
      return actual >= SIZE.panel.min ? Math.round(actual) : usePrefs.getState().panelWidth;
    },
    apply: (w) => {
      const sideW = sideCollapsed ? 0 : usePrefs.getState().sideWidth;
      const max = Math.max(SIZE.panel.min, window.innerWidth - sideW - 300);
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
      const max = Math.max(SIZE.panel.min, window.innerWidth - sideW - 300);
      const next = clamp(Math.round(w), SIZE.panel.min, max);
      appRef.current?.style.removeProperty("--panel-w");
      setPrefs({ panelWidth: next });
    },
  });

  const modalOpen = dialog !== null || lightbox !== null;
  const platform = capabilities().platform;
  const isMacDesktop = !narrow && platform === "macos";
  const panelLayoutOpen = !narrow && mode === "chat" && panelOpen;
  const panelMount = narrow ? view === "panel" : panelLayoutOpen;
  const panelShown = !modalOpen && panelMount;
  const sideActive = narrow ? view === "list" : !sideCollapsed;
  const sideShown = !modalOpen && sideActive;
  const mainShown = !modalOpen && (!narrow || view === "chat");

  return (
    <div
      ref={appRef}
      className={styles.app}
      data-platform={platform}
      data-narrow={narrow || undefined}
      data-view={narrow ? view : undefined}
      data-collapsed={sideCollapsed || undefined}
      data-panel={panelLayoutOpen || undefined}
    >
      {isMacDesktop ? (
        <div className={styles.macDragBar} data-tauri-drag-region aria-hidden="true" />
      ) : null}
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
        <ConnBanner />
        <UpdateBanner />
        <div key={mode} className={styles.stageEnter}>
          {mode === "settings" ? (
            <ErrorBoundary
              onReset={() =>
                useMesh.setState({ mode: "chat", settingsPage: null, narrowView: "list" })
              }
            >
              <Suspense fallback={null}>
                <SettingsView
                  key={hubId ?? "none"}
                  narrow={narrow}
                  collapsed={sideCollapsed}
                  onExpand={() => setCollapsed(false)}
                />
              </Suspense>
            </ErrorBoundary>
          ) : (
            <ChatView
              narrow={narrow}
              collapsed={sideCollapsed}
              onExpand={() => setCollapsed(false)}
            />
          )}
        </div>
      </main>
      <aside ref={panelRef} className={styles.panel} inert={!panelShown}>
        <div
          className={styles.panelDrag}
          title="拖动调整宽度，双击还原"
          onPointerDown={dragPanel}
          onDoubleClick={() => setPrefs({ panelWidth: SIZE.panel.def })}
        />
        <div className={styles.panelIn}>
          <ErrorBoundary onReset={() => setNarrowView("chat")}>
            {panelMount ? (
              <Suspense fallback={null}>
                <Workspace narrow={narrow} />
              </Suspense>
            ) : null}
          </ErrorBoundary>
        </div>
      </aside>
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
