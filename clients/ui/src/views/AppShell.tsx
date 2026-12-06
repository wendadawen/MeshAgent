// 应用骨架：宽屏「侧栏 + 主区 + 右侧工作区」三栏，窄屏三页滑动切换；全局快捷键与拖动调宽。

import { useEffect, useState } from "react";
import { Lightbox, Toasts } from "../components/overlays";
import { dispatchBack, registerBackHandler } from "../state/back";
import { SIZE, usePrefs } from "../state/prefs";
import { dismissToast, useMesh } from "../state/store";
import { openDialog, openLightbox, setNarrowView } from "../state/ui";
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
  const mode = useMesh((s) => s.mode);
  const view = useMesh((s) => s.narrowView);
  const panelOpen = useMesh((s) => (s.activeId ? (s.panels[s.activeId]?.open ?? false) : false));
  const toasts = useMesh((s) => s.toasts);
  const lightbox = useMesh((s) => s.lightbox);
  const setPrefs = usePrefs((s) => s.set);
  const sideCollapsed = !narrow && collapsed;

  useEffect(() => {
    const win = window as Window & { __meshHandleBack?: () => boolean };
    win.__meshHandleBack = dispatchBack;
    const off = registerBackHandler(() => {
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
    return () => {
      off();
      if (win.__meshHandleBack === dispatchBack) delete win.__meshHandleBack;
    };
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
      if (!(e.metaKey || e.ctrlKey)) return;
      const key = e.key.toLowerCase();
      if (key === "n") {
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
    get: () => usePrefs.getState().panelWidth,
    apply: (w) => {
      const max = Math.max(SIZE.panel.min, window.innerWidth - usePrefs.getState().sideWidth - 420);
      setPrefs({ panelWidth: clamp(w, SIZE.panel.min, max) });
    },
  });

  const panelShown = narrow ? view === "panel" : mode === "chat" && panelOpen;
  const sideShown = narrow ? view === "list" : !sideCollapsed;
  const mainShown = !narrow || view === "chat";

  return (
    <div
      className={styles.app}
      data-narrow={narrow || undefined}
      data-view={narrow ? view : undefined}
      data-collapsed={sideCollapsed || undefined}
      data-panel={(!narrow && panelShown) || undefined}
    >
      <aside className={styles.side} inert={!sideShown}>
        <div className={styles.sideIn}>
          <Sidebar narrow={narrow} onCollapse={() => setCollapsed(true)} />
        </div>
        <div
          className={styles.sideDrag}
          title="拖动调整宽度，双击还原"
          onMouseDown={dragSide}
          onDoubleClick={() => setPrefs({ sideWidth: SIZE.side.def })}
        />
      </aside>
      <main className={styles.main} inert={!mainShown}>
        <ConnBanner />
        <UpdateBanner />
        {mode === "settings" ? (
          <SettingsView
            narrow={narrow}
            collapsed={sideCollapsed}
            onExpand={() => setCollapsed(false)}
          />
        ) : (
          <ChatView
            narrow={narrow}
            collapsed={sideCollapsed}
            onExpand={() => setCollapsed(false)}
          />
        )}
      </main>
      <aside className={styles.panel} inert={!panelShown}>
        <div
          className={styles.panelDrag}
          title="拖动调整宽度，双击还原"
          onMouseDown={dragPanel}
          onDoubleClick={() => setPrefs({ panelWidth: SIZE.panel.def })}
        />
        <div className={styles.panelIn}>
          <Workspace narrow={narrow} />
        </div>
      </aside>
      <Dialogs />
      <Toasts items={toasts} onClose={dismissToast} />
      {lightbox ? <Lightbox src={lightbox} onClose={() => openLightbox(null)} /> : null}
    </div>
  );
}
