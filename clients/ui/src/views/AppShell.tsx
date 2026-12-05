// 静谧双栏响应式骨架（1:1 对齐 docs/prototype/meshagent.html，支持拖动调宽与全局快捷键）。

import { useEffect, useRef, useState } from "react";
import { Icon } from "../components/Icon";
import { lsGet, lsSet } from "../state/prefs";
import type { MeshController } from "../state/types";
import { ChatView } from "./ChatView";
import { NewSessionModal } from "./NewSessionModal";
import { SettingsView } from "./SettingsView";
import { SidebarView } from "./SidebarView";
import styles from "./AppShell.module.css";

type ViewMode = "chat" | "settings";

export function AppShell(props: { store: MeshController }) {
  const { store } = props;
  const appRef = useRef<HTMLDivElement>(null);
  const [narrow, setNarrow] = useState(false);
  const [collapsed, setCollapsed] = useState(false);
  const [dragging, setDragging] = useState(false);
  const [mobileView, setMobileView] = useState<"list" | "main">("list");
  const [mode, setMode] = useState<ViewMode>("chat");
  const [creating, setCreating] = useState(false);
  const [seedCwd, setSeedCwd] = useState<string | null>(null);
  const sideWRef = useRef<number>(Number(lsGet("meshagent.sideW")) || 268);

  useEffect(() => {
    appRef.current?.style.setProperty("--side-w", `${sideWRef.current}px`);
  }, []);

  useEffect(() => {
    const media = window.matchMedia("(max-width: 959px)");
    const apply = () => setNarrow(media.matches);
    apply();
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, []);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const mod = event.metaKey || event.ctrlKey;
      if (mod && event.key.toLowerCase() === "n") {
        event.preventDefault();
        setSeedCwd(null);
        setCreating(true);
      } else if (mod && event.key.toLowerCase() === "b" && !narrow) {
        event.preventDefault();
        setCollapsed((v) => !v);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [narrow]);

  const startSideDrag = (startX: number) => {
    if (narrow || collapsed) return;
    const baseW = sideWRef.current;
    setDragging(true);
    const onMove = (ev: MouseEvent) => {
      const next = Math.max(220, Math.min(440, baseW + ev.clientX - startX));
      sideWRef.current = next;
      appRef.current?.style.setProperty("--side-w", `${next}px`);
    };
    const onUp = () => {
      document.removeEventListener("mousemove", onMove);
      document.removeEventListener("mouseup", onUp);
      setDragging(false);
      lsSet("meshagent.sideW", String(sideWRef.current));
    };
    document.addEventListener("mousemove", onMove);
    document.addEventListener("mouseup", onUp);
  };

  const resetSideWidth = () => {
    sideWRef.current = 268;
    appRef.current?.style.setProperty("--side-w", "268px");
    lsSet("meshagent.sideW", "268");
  };

  const openCreate = (presetCwd?: string | null) => {
    setSeedCwd(presetCwd ?? null);
    setCreating(true);
  };

  const openSettings = () => {
    setMode("settings");
    setMobileView("main");
    void store.refreshDevices();
  };

  const appClasses = [
    styles.app,
    narrow ? styles.narrow : "",
    !narrow && collapsed ? styles.collapsed : "",
    dragging ? styles.dragging : "",
    narrow && mobileView === "list" ? styles.narrowList : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div className={appClasses} ref={appRef}>
      <SidebarView
        store={store}
        settingsOpen={mode === "settings"}
        onCollapse={() => setCollapsed(true)}
        onStartDrag={startSideDrag}
        onResetWidth={resetSideWidth}
        onCreate={openCreate}
        onSelectSession={(sessionId) => {
          store.selectSession(sessionId);
          setMode("chat");
          setMobileView("main");
        }}
        onOpenSettings={openSettings}
      />

      <main className={styles.main}>
        {store.connection.state === "reconnecting" ? (
          <div className={styles.connBanner}>
            <Icon name="spin" size={13} spin />
            <span>正在重连 Hub（第 {store.connection.attempt} 次）</span>
          </div>
        ) : null}

        {mode === "settings" ? (
          <SettingsView
            store={store}
            narrow={narrow}
            sidebarCollapsed={!narrow && collapsed}
            onExpandSidebar={() => setCollapsed(false)}
            onBack={() => setMobileView("list")}
          />
        ) : (
          <ChatView
            store={store}
            narrow={narrow}
            sidebarCollapsed={!narrow && collapsed}
            onBackToList={() => setMobileView("list")}
            onExpandSidebar={() => setCollapsed(false)}
            onCreate={() => openCreate(null)}
          />
        )}
      </main>

      {creating ? (
        <NewSessionModal
          store={store}
          initialCwd={seedCwd}
          onClose={() => setCreating(false)}
          onCreated={() => {
            setMode("chat");
            setMobileView("main");
          }}
        />
      ) : null}

      {store.notice ? (
        <div className={styles.toasts}>
          <button type="button" className={styles.toast} onClick={store.dismissNotice}>
            <Icon name="check" size={14} />
            <span>{store.notice}</span>
          </button>
        </div>
      ) : null}
    </div>
  );
}
