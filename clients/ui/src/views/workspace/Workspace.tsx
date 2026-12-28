// 右侧工作区（每个会话独立）：文件、Git、任务、协作与桌面端原生 Chromium 网页标签。

import { memo, useRef } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { capabilities } from "../../state/connection";
import { usePrefs } from "../../state/prefs";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { PanelState, PanelTab, Session } from "../../state/types";
import {
  DEFAULT_PANEL,
  selectTab,
  setNarrowView,
  togglePanel,
  togglePanelMaximized,
} from "../../state/ui";
import { useEffect } from "react";
import { CollaborationTab } from "../chat/Collaboration";
import { FilesTab } from "./FilesTab";
import { GitTab } from "./GitTab";
import { TasksTab } from "./TasksTab";
import { WebTab } from "./WebTab";
import styles from "./Workspace.module.css";

export function Workspace(props: { narrow: boolean }) {
  const session = useActiveSession();
  const panel = useMesh((s) => (session ? s.panels[session.id] : undefined)) ?? DEFAULT_PANEL;
  const narrowView = useMesh((s) => s.narrowView);
  const mode = useMesh((s) => s.mode);
  // 宽屏设置页缩窄时也必须判 mode === "chat"，避免后台幽灵挂载并扇出目录树 RPC。
  const mounted =
    mode === "chat" && (props.narrow ? panel.open || narrowView === "panel" : panel.open);
  // 兜底防线：独立渲染或瞬态切换中若活跃会话消失，立即退回列表视图避免滞留空面板。
  useEffect(() => {
    if (props.narrow && narrowView === "panel" && !session) {
      setNarrowView("list");
    }
  }, [props.narrow, narrowView, session]);
  if (!session || !mounted) return null;
  const panelActive = !props.narrow || narrowView === "panel";
  return <Panel session={session} panel={panel} narrow={props.narrow} panelActive={panelActive} />;
}

// 屏蔽流式 session_updated / context_updated 对右侧工作区标签页的无效全量重绘。
const Panel = memo(
  function Panel(props: {
    session: Session;
    panel: PanelState;
    narrow: boolean;
    panelActive: boolean;
  }) {
    const { session, panel, panelActive } = props;
    const hubId = useMesh((s) => s.hubId);
    const panelMaximized = usePrefs((s) => s.panelMaximized);
    const sideCollapsed = usePrefs((s) => s.sideCollapsed);
    const setPrefs = usePrefs((s) => s.set);
    const childCount = useMesh((s) => {
      if (session.parent_id) return 0;
      const fromCollab = s.collabs[session.id]?.length ?? 0;
      let fromSessions = 0;
      for (const x of s.sessions) {
        if (x.parent_id === session.id) fromSessions += 1;
      }
      return Math.max(fromCollab, fromSessions);
    });
    const caps = capabilities();
    const canNativeBrowser = caps.canNativeBrowser;
    const maxShortcut = caps.platform === "macos" ? "⌘⌥E" : "Ctrl+Alt+E";

    const scopeKey = `${hubId ?? ""}\0${session.id}`;
    const visitedScopeRef = useRef<string>(scopeKey);
    const visitedRef = useRef<Set<PanelTab>>(new Set());
    if (visitedScopeRef.current !== scopeKey) {
      visitedScopeRef.current = scopeKey;
      visitedRef.current = new Set();
    }

    const fixed: [PanelTab, string][] = [
      ["files", "文件"],
      ...(session.cwd ? [["git", "Git"] as [PanelTab, string]] : []),
      ["tasks", "任务"],
      ...(!session.parent_id && childCount > 0 ? [["collab", "协作"] as [PanelTab, string]] : []),
      ...(canNativeBrowser ? [["web", "网页"] as [PanelTab, string]] : []),
    ];
    const tab: PanelTab =
      (panel.tab === "git" && !session.cwd) ||
      (panel.tab === "collab" && (session.parent_id || childCount === 0)) ||
      (panel.tab === "web" && !canNativeBrowser)
        ? "files"
        : panel.tab;
    visitedRef.current.add(tab);
    const visited = visitedRef.current;

    return (
      <div className={styles.panel}>
        <div className={styles.tabBar}>
          {props.narrow ? (
            <IconButton title="返回" onClick={() => setNarrowView("chat")}>
              <Icon name="back" size={15} />
            </IconButton>
          ) : sideCollapsed && panelMaximized ? (
            <IconButton title="展开侧栏" onClick={() => setPrefs({ sideCollapsed: false })}>
              <Icon name="sidebar" size={14} />
            </IconButton>
          ) : null}
          <div className={styles.tabStrip}>
            <div className={styles.fixedTabs} role="tablist" aria-label="工作区标签页">
              {fixed.map(([id, label]) => (
                <button
                  key={id}
                  type="button"
                  role="tab"
                  aria-selected={tab === id}
                  className={tab === id ? `${styles.tab} ${styles.tabOn}` : styles.tab}
                  onClick={() => selectTab(session.id, id)}
                >
                  {label}
                </button>
              ))}
            </div>
          </div>
          {props.narrow ? null : (
            <div className={styles.panelActions}>
              <IconButton
                title={
                  panelMaximized ? `还原工作区（${maxShortcut}）` : `最大化工作区（${maxShortcut}）`
                }
                active={panelMaximized}
                aria-pressed={panelMaximized}
                onClick={() => togglePanelMaximized(session.id)}
              >
                <Icon name="maximize" size={14} />
              </IconButton>
              <IconButton title="收起工作区" active onClick={() => togglePanel(session.id, false)}>
                <Icon name="panelR" />
              </IconButton>
            </div>
          )}
        </div>
        <div className={styles.body}>
          {visited.has("files") ? (
            <div hidden={tab !== "files"} className={styles.tabPane}>
              <FilesTab
                key={session.id}
                session={session}
                active={panelActive && tab === "files"}
              />
            </div>
          ) : null}
          {session.cwd && visited.has("git") ? (
            <div hidden={tab !== "git"} className={styles.tabPane}>
              <GitTab
                key={`${hubId ?? ""}\0${session.id}\0${session.cwd ?? ""}`}
                session={session}
                active={panelActive && tab === "git"}
              />
            </div>
          ) : null}
          {visited.has("tasks") ? (
            <div hidden={tab !== "tasks"} className={styles.tabPane}>
              <TasksTab
                key={session.id}
                session={session}
                active={panelActive && tab === "tasks"}
              />
            </div>
          ) : null}
          {!session.parent_id && childCount > 0 && visited.has("collab") ? (
            <div hidden={tab !== "collab"} className={styles.tabPane}>
              <CollaborationTab
                key={session.id}
                session={session}
                active={panelActive && tab === "collab"}
              />
            </div>
          ) : null}
          {canNativeBrowser && visited.has("web") ? (
            <div hidden={tab !== "web"} className={styles.tabPane}>
              <WebTab
                key={session.parent_id ?? session.id}
                sessionId={session.parent_id ?? session.id}
                active={panelActive && tab === "web"}
              />
            </div>
          ) : null}
        </div>
      </div>
    );
  },
  (prev, next) =>
    prev.narrow === next.narrow &&
    prev.panelActive === next.panelActive &&
    prev.panel === next.panel &&
    prev.session.id === next.session.id &&
    prev.session.cwd === next.session.cwd &&
    prev.session.parent_id === next.session.parent_id &&
    prev.session.archived === next.session.archived,
);
