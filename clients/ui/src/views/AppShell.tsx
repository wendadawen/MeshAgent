// 响应式骨架：宽屏左栏可折叠，窄屏列表与对话单屏切换。

import { useEffect, useState } from "react";
import { Button } from "../components/Button";
import { StatusDot, type StatusTone } from "../components/StatusDot";
import type { MeshController } from "../state/types";
import { ChatView } from "./ChatView";
import { NewSessionModal } from "./NewSessionModal";
import { SidebarView } from "./SidebarView";
import styles from "./AppShell.module.css";

export function AppShell(props: { store: MeshController }) {
  const { store } = props;
  const [narrow, setNarrow] = useState(false);
  const [collapsed, setCollapsed] = useState(false);
  const [chatOpen, setChatOpen] = useState(false);
  const [creating, setCreating] = useState(false);
  const link = describeLink(store.connection);
  const showList = narrow ? !chatOpen : !collapsed;
  const showChat = narrow ? chatOpen : true;

  useEffect(() => {
    const media = window.matchMedia("(max-width: 959px)");
    const apply = () => setNarrow(media.matches);
    apply();
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, []);

  return (
    <div className={styles.shell}>
      <header className={styles.top}>
        {narrow && chatOpen ? <Button variant="ghost" onClick={() => setChatOpen(false)}>返回</Button> : null}
        <StatusDot tone={link.tone} />
        <span className={styles.link} title={link.detail}>{link.label}</span>
        <span className={styles.grow} />
        {store.capabilities.canManageLocalDaemon ? (
          <Button variant="secondary" disabled={store.daemonBusy} onClick={() => void store.toggleDaemon()}>
            {store.daemonBusy ? "请稍候" : store.daemon.running ? "停止" : "启动"}
          </Button>
        ) : null}
        <Button variant="ghost" onClick={store.toggleTheme}>{store.theme === "dark" ? "浅色" : "深色"}</Button>
        {narrow ? null : (
          <Button variant="ghost" onClick={() => setCollapsed((value) => !value)}>{collapsed ? "会话" : "收起"}</Button>
        )}
      </header>
      <div className={styles.body}>
        {showList ? (
          <SidebarView
            sessions={store.sessions}
            activeId={store.activeId}
            query={store.query}
            archived={store.showArchived}
            onQuery={store.setQuery}
            onArchived={store.setShowArchived}
            onCreate={() => setCreating(true)}
            onSelect={(sessionId) => {
              store.selectSession(sessionId);
              setChatOpen(true);
            }}
          />
        ) : null}
        {showChat ? <ChatView store={store} /> : null}
      </div>
      {creating ? (
        <NewSessionModal
          store={store}
          onClose={() => setCreating(false)}
          onCreated={() => setChatOpen(true)}
        />
      ) : null}
      {store.notice ? (
        <button type="button" className={styles.toast} onClick={store.dismissNotice}>{store.notice}</button>
      ) : null}
    </div>
  );
}

function describeLink(connection: MeshController["connection"]): { tone: StatusTone; label: string; detail?: string } {
  switch (connection.state) {
    case "connected":
      return { tone: "online", label: connection.server.name };
    case "connecting":
      return { tone: "running", label: "连接中" };
    case "reconnecting":
      return { tone: "error", label: `重连中（第 ${connection.attempt} 次）`, detail: connection.lastError };
    default:
      return { tone: "offline", label: "未连接" };
  }
}
