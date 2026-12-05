// 静谧双栏响应式骨架：无双顶栏堆砌，桌面宽屏可折叠侧栏，窄屏（<960px）平滑滑切。

import { useEffect, useState } from "react";
import { Icon } from "../components/Icon";
import type { MeshController } from "../state/types";
import { ChatView } from "./ChatView";
import { NewSessionModal } from "./NewSessionModal";
import { SettingsView } from "./SettingsView";
import { SidebarView } from "./SidebarView";
import styles from "./AppShell.module.css";

type ViewMode = "chat" | "settings";

export function AppShell(props: { store: MeshController }) {
  const { store } = props;
  const [narrow, setNarrow] = useState(false);
  const [collapsed, setCollapsed] = useState(false);
  const [mobileView, setMobileView] = useState<"list" | "main">("list");
  const [mode, setMode] = useState<ViewMode>("chat");
  const [creating, setCreating] = useState(false);
  const [seedCwd, setSeedCwd] = useState<string | null>(null);

  useEffect(() => {
    const media = window.matchMedia("(max-width: 959px)");
    const apply = () => setNarrow(media.matches);
    apply();
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, []);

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
    narrow && mobileView === "list" ? styles.narrowList : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div className={appClasses}>
      <SidebarView
        store={store}
        settingsOpen={mode === "settings"}
        onCollapse={() => setCollapsed(true)}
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
            onBack={() => {
              if (narrow) setMobileView("list");
              setMode("chat");
            }}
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
            <span>{store.notice}</span>
          </button>
        </div>
      ) : null}
    </div>
  );
}
