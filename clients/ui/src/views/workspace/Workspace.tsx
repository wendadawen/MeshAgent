// 右侧工作区（每个会话独立）：文件、Git、任务、协作，以及直接融进顶栏的桌面端原生 Chromium 网页标签。

import { memo, useEffect, useLayoutEffect, useMemo, useRef } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { capabilities } from "../../state/connection";
import {
  activateDesktopBrowserTab,
  closeDesktopBrowserTab,
  createDesktopBrowserTab,
  selectSessionBrowserTabs,
  setDesktopBrowserSession,
  useDesktopBrowser,
} from "../../state/desktopBrowser";
import { usePrefs } from "../../state/prefs";
import { useActiveSession, useIsRemoteHub } from "../../state/selectors";
import { countChildrenByParent, sessionById, sessionGroups } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import type { PanelState, PanelTab, Session } from "../../state/types";
import {
  DEFAULT_PANEL,
  selectTab,
  setNarrowView,
  togglePanel,
  togglePanelMaximized,
} from "../../state/ui";
import { CollaborationTab } from "../chat/Collaboration";
import { FilesTab } from "./FilesTab";
import { GitTab } from "./GitTab";
import { TasksTab } from "./TasksTab";
import { WebTab } from "./WebTab";
import styles from "./Workspace.module.css";

function formatWebTabTitle(title: string, url: string): string {
  const cleanTitle = title.trim();
  if (cleanTitle && cleanTitle !== "about:blank") return cleanTitle;
  const cleanUrl = url.trim();
  if (cleanUrl && cleanUrl !== "about:blank") {
    try {
      return new URL(cleanUrl).host || cleanUrl;
    } catch {
      return cleanUrl;
    }
  }
  return "新标签页";
}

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
    const rootId = session.parent_id ?? session.id;
    const rootSession = useMesh((s) =>
      session.parent_id ? (sessionById(s.sessions, session.parent_id) ?? session) : session,
    );
    const childCount = useMesh((s) =>
      Math.max(s.collabs[rootId]?.length ?? 0, countChildrenByParent(s.sessions, rootId)),
    );
    const activeBgTaskCount = useMesh((s) => {
      let total = sessionById(s.sessions, session.id)?.active_bg_tasks ?? 0;
      for (const childId of sessionGroups(s.sessions).children.get(session.id) ?? []) {
        total += sessionById(s.sessions, childId)?.active_bg_tasks ?? 0;
      }
      return total;
    });
    const caps = capabilities();
    const isRemoteHub = useIsRemoteHub();
    const canNativeBrowser = caps.canNativeBrowser && !isRemoteHub;
    const maxShortcut = caps.platform === "macos" ? "⌘⌥E" : "Ctrl+Alt+E";
    const browserOwnerId = session.parent_id ?? session.id;
    const allBrowserTabs = useDesktopBrowser((s) => s.tabs);
    const browserActiveId = useDesktopBrowser((s) => s.activeId);
    const browserActiveBySession = useDesktopBrowser((s) => s.activeBySession);
    const { tabs: webTabs, activeTab: activeWebTab } = useMemo(
      () =>
        canNativeBrowser
          ? selectSessionBrowserTabs(
              allBrowserTabs,
              browserActiveId,
              browserActiveBySession,
              browserOwnerId,
            )
          : { tabs: [], activeTab: null },
      [canNativeBrowser, allBrowserTabs, browserActiveId, browserActiveBySession, browserOwnerId],
    );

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
      ...(childCount > 0 ? [["collab", "协作"] as [PanelTab, string]] : []),
      ...(!canNativeBrowser || webTabs.length === 0 ? [["web", "网页"] as [PanelTab, string]] : []),
    ];
    const tab: PanelTab =
      (panel.tab === "git" && !session.cwd) || (panel.tab === "collab" && childCount === 0)
        ? "files"
        : panel.tab;
    visitedRef.current.add(tab);
    const visited = visitedRef.current;

    // 加号固定在滚动区外，新开或切到的网页标签要自己滚进视野。
    const webOnRef = useRef<HTMLDivElement>(null);
    const selectedWebId = tab === "web" ? activeWebTab?.id : undefined;
    useLayoutEffect(() => {
      webOnRef.current?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
    }, [selectedWebId]);

    const handleOpenNewWebTab = () => {
      setDesktopBrowserSession(browserOwnerId);
      selectTab(session.id, "web");
      void createDesktopBrowserTab(undefined, browserOwnerId);
    };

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
                  {id === "tasks" && activeBgTaskCount > 0 ? (
                    <>
                      {" "}
                      <span className={styles.tabCount}>{activeBgTaskCount}</span>
                    </>
                  ) : null}
                </button>
              ))}
            </div>
            {canNativeBrowser && webTabs.length > 0 ? (
              <>
                <span className={styles.tabSep} aria-hidden="true" />
                <div className={styles.webTabs} role="tablist" aria-label="网页标签页">
                  {webTabs.map((t) => {
                    const isSelected = tab === "web" && activeWebTab?.id === t.id;
                    const title = formatWebTabTitle(t.title, t.url);
                    return (
                      <div
                        key={t.id}
                        ref={isSelected ? webOnRef : undefined}
                        className={
                          isSelected ? `${styles.webTab} ${styles.webTabOn}` : styles.webTab
                        }
                      >
                        <button
                          type="button"
                          role="tab"
                          aria-selected={isSelected}
                          className={styles.webTabBtn}
                          title={title}
                          onClick={() => {
                            setDesktopBrowserSession(browserOwnerId);
                            selectTab(session.id, "web");
                            void activateDesktopBrowserTab(t.id);
                          }}
                        >
                          <Icon
                            name={t.loading ? "spin" : "globe"}
                            size={12}
                            className={t.loading ? styles.webTabSpin : styles.webTabIco}
                          />
                          <span className={styles.webTabTitle}>{title}</span>
                        </button>
                        {isSelected ? (
                          <button
                            type="button"
                            className={styles.webTabClose}
                            aria-label={`关闭 ${title}`}
                            onClick={() => void closeDesktopBrowserTab(t.id)}
                          >
                            <Icon name="x" size={11} />
                          </button>
                        ) : null}
                      </div>
                    );
                  })}
                </div>
              </>
            ) : null}
          </div>
          {canNativeBrowser && webTabs.length > 0 ? (
            <IconButton
              size="sm"
              title="新建网页标签"
              aria-label="新建网页标签"
              onClick={handleOpenNewWebTab}
            >
              <Icon name="plus" size={13} />
            </IconButton>
          ) : null}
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
          {childCount > 0 && visited.has("collab") ? (
            <div hidden={tab !== "collab"} className={styles.tabPane}>
              <CollaborationTab
                key={rootId}
                session={rootSession}
                activeSessionId={session.id}
                active={panelActive && tab === "collab"}
              />
            </div>
          ) : null}
          {visited.has("web") ? (
            <div hidden={tab !== "web"} className={styles.tabPane}>
              <WebTab
                key={canNativeBrowser ? browserOwnerId : session.id}
                sessionId={session.id}
                ownerId={browserOwnerId}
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
    prev.session.parent_id === next.session.parent_id &&
    prev.session.cwd === next.session.cwd &&
    prev.session.archived === next.session.archived,
);
