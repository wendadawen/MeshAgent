// 应用骨架：宽屏「侧栏 + 主区 + 右侧工作区」三栏，窄屏三页滑动切换；全局快捷键与拖动调宽。

import { useEffect, useRef, useState } from "react";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { Lightbox, Toasts } from "../components/overlays";
import { markSessionRead } from "../state/actions";
import { registerBackHandler } from "../state/back";
import { capabilities } from "../state/connection";
import { SIZE, usePrefs } from "../state/prefs";
import { dismissToast, useMesh } from "../state/store";
import { closeDialog, downloadFile, openDialog, openLightbox, setNarrowView } from "../state/ui";
import { ChatView } from "./chat/ChatView";
import { ConnBanner } from "./ConnBanner";
import { UpdateBanner } from "./UpdateBanner";
import { Dialogs } from "./dialogs/Dialogs";
import { clamp, useDragSize, useNarrow } from "./hooks";
import { SettingsView } from "./settings/SettingsView";
import { Sidebar } from "./sidebar/Sidebar";
import { Workspace } from "./workspace/Workspace";
import styles from "./AppShell.module.css";

export function AppShell() {
  const narrow = useNarrow();
  const [collapsed, setCollapsed] = useState(false);
  const panelRef = useRef<HTMLElement | null>(null);
  const hubId = useMesh((s) => s.hubId);
  const activeId = useMesh((s) => s.activeId);
  const activeUnread = useMesh((s) =>
    s.activeId ? (s.sessions.find((x) => x.id === s.activeId)?.unread ?? false) : false,
  );
  const connected = useMesh((s) => s.connection.state === "connected");
  const mode = useMesh((s) => s.mode);
  const view = useMesh((s) => s.narrowView);
  const dialog = useMesh((s) => s.dialog);
  const panelOpen = useMesh((s) => (s.activeId ? (s.panels[s.activeId]?.open ?? false) : false));
  const toasts = useMesh((s) => s.toasts);
  const lightbox = useMesh((s) => s.lightbox);
  const setPrefs = usePrefs((s) => s.set);
  const sideCollapsed = !narrow && collapsed;

  useEffect(() => {
    const syncRead = () => {
      if (!connected || !activeId || !activeUnread) return;
      if (mode !== "chat" || (narrow && view !== "chat")) return;
      if (typeof document !== "undefined" && document.hidden) return;
      void markSessionRead(activeId);
    };
    syncRead();
    document.addEventListener("visibilitychange", syncRead);
    return () => document.removeEventListener("visibilitychange", syncRead);
  }, [connected, activeId, activeUnread, mode, narrow, view]);

  useEffect(() => {
    return registerBackHandler(() => {
      // 优先收起已展开的可搜索下拉弹层（不直接跨越组件边界引用 state）
      if (document.querySelector("[data-ss-pop]")) {
        document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
        return true;
      }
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

  useEffect(() => {
    if (!lightbox) return;
    return registerBackHandler(() => {
      openLightbox(null);
      return true;
    });
  }, [lightbox]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const mod = capabilities().platform === "macos" ? e.metaKey && !e.ctrlKey : e.ctrlKey;
      if (!mod) return;
      const key = e.key.toLowerCase();
      const s = useMesh.getState();
      if (
        key === "n" &&
        s.hubId &&
        !s.dialog &&
        !s.lightbox &&
        !document.querySelector("[data-fullscreen-overlay]")
      ) {
        e.preventDefault();
        openDialog({ kind: "new", dir: null, noDir: false });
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
    apply: (w) => setPrefs({ sideWidth: clamp(w, SIZE.side.min, SIZE.side.max) }),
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
      setPrefs({ panelWidth: clamp(w, SIZE.panel.min, max) });
    },
  });

  const modalOpen = dialog !== null || lightbox !== null;
  const panelLayoutOpen = !narrow && mode === "chat" && panelOpen;
  const panelShown = !modalOpen && (narrow ? view === "panel" : panelLayoutOpen);
  const sideShown = !modalOpen && (narrow ? view === "list" : !sideCollapsed);
  const mainShown = !modalOpen && (!narrow || view === "chat");

  return (
    <div
      className={styles.app}
      data-narrow={narrow || undefined}
      data-view={narrow ? view : undefined}
      data-collapsed={sideCollapsed || undefined}
      data-panel={panelLayoutOpen || undefined}
    >
      <aside className={styles.side} inert={!sideShown}>
        <div className={styles.sideIn}>
          <Sidebar narrow={narrow} onCollapse={() => setCollapsed(true)} />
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
              <SettingsView
                key={hubId ?? "none"}
                narrow={narrow}
                collapsed={sideCollapsed}
                onExpand={() => setCollapsed(false)}
              />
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
            <Workspace narrow={narrow} />
          </ErrorBoundary>
        </div>
      </aside>
      <ErrorBoundary onReset={closeDialog}>
        <Dialogs />
      </ErrorBoundary>
      <Toasts items={toasts} onClose={dismissToast} />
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
