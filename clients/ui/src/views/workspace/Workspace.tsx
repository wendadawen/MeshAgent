// 右侧工作区（每个会话独立）：文件、Git、任务与宿主机真实浏览器实况（单层统一顶栏）。

import { memo, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { capabilities } from "../../state/connection";
import { reportError } from "../../state/errors";
import { usePrefs } from "../../state/prefs";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo, PanelState, PanelTabItem, Session } from "../../state/types";
import {
  bumpWebSyncGen,
  closeTab,
  DEFAULT_PANEL,
  finishWebTargetClosing,
  getWebSyncGen,
  isWebTargetClosing,
  markWebTargetClosing,
  selectTab,
  setNarrowView,
  syncWebTabs,
  togglePanel,
  togglePanelMaximized,
} from "../../state/ui";
import {
  closeCdpTab,
  createWebTab,
  ensureWebBrowser,
  getWebBrowserStatus,
  listCdpTargets,
  onWorkspaceEvent,
} from "../../state/workspace";
import { CollaborationTab } from "../chat/Collaboration";
import { FilesTab } from "./FilesTab";
import { GitTab } from "./GitTab";
import { TasksTab } from "./TasksTab";
import { WebTab, closeSessionWebBrowser } from "./WebTab";
import styles from "./Workspace.module.css";

export function Workspace(props: { narrow: boolean }) {
  const session = useActiveSession();
  const panel = useMesh((s) => (session ? s.panels[session.id] : undefined)) ?? DEFAULT_PANEL;
  const visible = useMesh((s) =>
    props.narrow ? s.narrowView === "panel" : s.mode === "chat" && panel.open,
  );
  if (!session || !visible) return null;
  return <Panel session={session} panel={panel} narrow={props.narrow} />;
}

// 屏蔽流式 session_updated / context_updated 对右侧工作区标签页的无效全量重绘。
const Panel = memo(
  function Panel(props: { session: Session; panel: PanelState; narrow: boolean }) {
    const { session, panel } = props;
    const hubId = useMesh((s) => s.hubId);
    const connected = useMesh((s) => s.connection.state === "connected");
    const panelMaximized = usePrefs((s) => s.panelMaximized);
    const childCount = useMesh((s) => {
      if (session.parent_id) return 0;
      const fromCollab = s.collabs[session.id]?.length ?? 0;
      let fromSessions = 0;
      for (const x of s.sessions) {
        if (x.parent_id === session.id) fromSessions += 1;
      }
      return Math.max(fromCollab, fromSessions);
    });
    const maxShortcut = capabilities().platform === "macos" ? "⌘⌥E" : "Ctrl+Alt+E";
    const rootOwnerId = session.parent_id ?? session.id;
    const activeDynRef = useRef<HTMLDivElement | null>(null);
    const panelRef = useRef(panel);
    panelRef.current = panel;
    const knownPortRef = useRef<number | null>(null);
    const knownHeadedRef = useRef<boolean | undefined>(undefined);
    const scopeRef = useRef({ hubId, sessionId: session.id });
    scopeRef.current = { hubId, sessionId: session.id };
    const [creatingWeb, setCreatingWeb] = useState(false);

    const livePort = panel.tabs.find((t) => t.cdpPort)?.cdpPort;
    if (livePort) knownPortRef.current = livePort;
    const liveHeaded = panel.tabs.find((t) => t.cdpHeaded !== undefined)?.cdpHeaded;
    if (liveHeaded !== undefined) knownHeadedRef.current = liveHeaded;

    useEffect(() => {
      knownPortRef.current = panelRef.current.tabs.find((t) => t.cdpPort)?.cdpPort ?? null;
      knownHeadedRef.current = panelRef.current.tabs.find(
        (t) => t.cdpHeaded !== undefined,
      )?.cdpHeaded;
      setCreatingWeb(false);
    }, [hubId, rootOwnerId, session.id]);

    const scopeKey = `${hubId ?? ""}\0${session.id}`;
    const visitedScopeRef = useRef<string>(scopeKey);
    const visitedRef = useRef<Set<string>>(new Set());
    if (visitedScopeRef.current !== scopeKey) {
      visitedScopeRef.current = scopeKey;
      visitedRef.current = new Set();
    }
    const fixed: [string, string][] = [
      ["files", "文件"],
      ...(session.cwd ? [["git", "Git"] as [string, string]] : []),
      ["tasks", "任务"],
      ...(!session.parent_id && childCount > 0 ? [["collab", "协作"] as [string, string]] : []),
    ];
    const tab =
      (panel.tab === "git" && !session.cwd) ||
      (panel.tab === "collab" && (session.parent_id || childCount === 0))
        ? "files"
        : panel.tab;
    const dynamic = panel.tabs.find((t) => t.id === tab);
    if (!dynamic) visitedRef.current.add(tab);
    const visited = visitedRef.current;

    useEffect(() => {
      activeDynRef.current?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
    }, [tab]);

    // 以宿主机 Chrome 为唯一真源：首载、切会话与收到变更广播时只读同步，绝不隐式启动浏览器。
    useEffect(() => {
      if (!connected) return;
      let alive = true;
      let inFlight = false;
      let pendingFollow: string | null | undefined;
      const expectedHub = hubId;
      const hubOk = () => alive && useMesh.getState().hubId === expectedHub;

      const syncFromHub = async (followId: string | null) => {
        if (!hubOk()) return;
        if (inFlight) {
          if (followId !== null || pendingFollow === undefined) pendingFollow = followId;
          return;
        }
        inFlight = true;
        const syncGen = getWebSyncGen(session.id);
        try {
          const info = await getWebBrowserStatus();
          if (!hubOk()) return;
          const port = info.port > 0 ? info.port : 0;
          knownPortRef.current = port > 0 ? port : null;
          const headed = port > 0 ? Boolean(info.headed) : undefined;
          knownHeadedRef.current = headed;
          const targets = port > 0 ? await listCdpTargets(port, session.id) : [];
          if (!hubOk()) return;
          const viewingWeb = panelRef.current.tabs.some((t) => t.id === panelRef.current.tab);
          syncWebTabs(session.id, port, targets, viewingWeb ? followId : null, syncGen, headed);
        } catch {
          // 瞬态刷新失败不打断用户当前页面
        } finally {
          inFlight = false;
          if (pendingFollow !== undefined && hubOk()) {
            const nextFollow = pendingFollow;
            pendingFollow = undefined;
            void syncFromHub(nextFollow);
          }
        }
      };

      void syncFromHub(null);
      const off = onWorkspaceEvent((env) => {
        if (
          env.event.type === "web_targets_changed" &&
          (!env.event.owner_id || env.event.owner_id === rootOwnerId)
        ) {
          void syncFromHub(env.event.active_target_id);
        }
      });
      return () => {
        alive = false;
        off();
      };
    }, [rootOwnerId, session.id, hubId, connected]);

    const handleCloseBrowser = async () => {
      if (!connected) return;
      knownPortRef.current = null;
      knownHeadedRef.current = undefined;
      await closeSessionWebBrowser(session.id);
    };

    const handleCloseTab = (item: PanelTabItem) => {
      if (item.cdpPort) knownPortRef.current = item.cdpPort;
      const targetId = item.cdpPort && item.cdpTarget ? item.cdpTarget.id : null;
      if (targetId) markWebTargetClosing(session.id, targetId);
      bumpWebSyncGen(session.id);
      closeTab(session.id, item.id);
      if (item.cdpPort && targetId) {
        void closeCdpTab(item.cdpPort, targetId, session.id)
          .catch(() => undefined)
          .finally(() => {
            finishWebTargetClosing(session.id, targetId);
          });
      }
    };

    const handleNewWebTab = async () => {
      if (!connected || creatingWeb) return;
      const expectedHub = hubId;
      const expectedSession = session.id;
      const startGen = getWebSyncGen(expectedSession);
      const stillSame = () =>
        scopeRef.current.hubId === expectedHub && scopeRef.current.sessionId === expectedSession;
      const genOk = () => stillSame() && startGen === getWebSyncGen(expectedSession);
      setCreatingWeb(true);
      try {
        const existingTabs = panelRef.current.tabs;
        const existingPort = existingTabs.find((t) => t.cdpPort)?.cdpPort ?? knownPortRef.current;
        if (existingTabs.length === 0 || !existingPort) {
          const info = await ensureWebBrowser(expectedSession);
          if (!genOk()) return;
          knownPortRef.current = info.port;
          const headed = Boolean(info.headed);
          knownHeadedRef.current = headed;
          const ownTargets = info.port > 0 ? await listCdpTargets(info.port, expectedSession) : [];
          if (!genOk()) return;
          const visibleTargets = ownTargets.filter(
            (t) => !isWebTargetClosing(expectedSession, t.id),
          );
          if (visibleTargets.length > 0) {
            const active = visibleTargets[visibleTargets.length - 1]!;
            const commitGen = bumpWebSyncGen(expectedSession);
            syncWebTabs(expectedSession, info.port, visibleTargets, active.id, commitGen, headed);
          } else {
            const created = await createWebTab(info.port, expectedSession, null);
            if (!genOk()) return;
            const merged = new Map<string, CdpTargetInfo>();
            for (const t of visibleTargets) merged.set(t.id, t);
            for (const tabItem of panelRef.current.tabs) {
              const t = tabItem.cdpTarget;
              if (t && !isWebTargetClosing(expectedSession, t.id)) merged.set(t.id, t);
            }
            if (!isWebTargetClosing(expectedSession, created.id)) merged.set(created.id, created);
            const commitGen = bumpWebSyncGen(expectedSession);
            syncWebTabs(
              expectedSession,
              info.port,
              [...merged.values()],
              created.id,
              commitGen,
              headed,
            );
          }
          return;
        }
        let port = existingPort;
        let headed: boolean | undefined;
        let created: CdpTargetInfo;
        try {
          created = await createWebTab(port, expectedSession, null);
        } catch {
          if (!genOk()) return;
          const info = await ensureWebBrowser(expectedSession);
          if (!genOk()) return;
          port = info.port;
          headed = Boolean(info.headed);
          created = await createWebTab(port, expectedSession, null);
        }
        if (!genOk()) return;
        knownPortRef.current = port;
        if (headed !== undefined) knownHeadedRef.current = headed;
        const liveTargets = await listCdpTargets(port, expectedSession).catch(() => null);
        if (!genOk()) return;
        const baseTargets =
          liveTargets ??
          panelRef.current.tabs
            .map((t) => t.cdpTarget)
            .filter((t): t is CdpTargetInfo => Boolean(t));
        const visibleTargets = baseTargets.filter(
          (t) => !isWebTargetClosing(expectedSession, t.id),
        );
        const merged = visibleTargets.some((t) => t.id === created.id)
          ? visibleTargets
          : [...visibleTargets, created];
        const commitGen = bumpWebSyncGen(expectedSession);
        syncWebTabs(
          expectedSession,
          port,
          merged,
          created.id,
          commitGen,
          headed ?? knownHeadedRef.current,
        );
      } catch (err) {
        if (genOk()) reportError(err);
      } finally {
        if (stillSame()) setCreatingWeb(false);
      }
    };

    return (
      <div className={styles.panel}>
        <div className={styles.tabBar}>
          {props.narrow ? (
            <IconButton title="返回" onClick={() => setNarrowView("chat")}>
              <Icon name="back" size={15} />
            </IconButton>
          ) : null}
          <div className={styles.tabStrip}>
            <div className={styles.fixedTabs}>
              {fixed.map(([id, label]) => (
                <button
                  key={id}
                  type="button"
                  className={tab === id ? `${styles.tab} ${styles.tabOn}` : styles.tab}
                  onClick={() => selectTab(session.id, id)}
                >
                  {label}
                </button>
              ))}
            </div>
            {panel.tabs.length > 0 ? (
              <div className={styles.dynTabs}>
                {panel.tabs.map((t) => {
                  const isActive = tab === t.id;
                  return (
                    <div
                      key={t.id}
                      ref={isActive ? activeDynRef : null}
                      className={
                        isActive
                          ? `${styles.tab} ${styles.dynTab} ${styles.tabOn}`
                          : `${styles.tab} ${styles.dynTab}`
                      }
                    >
                      <button
                        type="button"
                        className={styles.tabBtn}
                        title={t.title}
                        onClick={() => selectTab(session.id, t.id)}
                      >
                        <Icon name="globe" size={14} />
                        <span className={styles.tabLabel}>{t.title}</span>
                      </button>
                      <button
                        type="button"
                        className={styles.tabClose}
                        aria-label={`关闭 ${t.title}`}
                        onClick={() => handleCloseTab(t)}
                      >
                        <Icon name="x" size={11} />
                      </button>
                    </div>
                  );
                })}
              </div>
            ) : null}
            <div className={styles.addTabWrap}>
              <button
                type="button"
                className={styles.addWebBtn}
                title="新建网页标签"
                aria-label="新建网页标签"
                disabled={!connected || creatingWeb}
                onClick={() => void handleNewWebTab()}
              >
                <Icon name="globe" size={13} />
                <Icon name="plus" size={11} />
              </button>
              {panel.tabs.length > 0 ? (
                <IconButton
                  title="关闭全部网页并退出浏览器"
                  disabled={!connected || creatingWeb}
                  onClick={() => void handleCloseBrowser()}
                >
                  <Icon name="power" size={13} />
                </IconButton>
              ) : null}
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
            <div hidden={Boolean(dynamic) || tab !== "files"} className={styles.tabPane}>
              <FilesTab key={session.id} session={session} active={!dynamic && tab === "files"} />
            </div>
          ) : null}
          {session.cwd && visited.has("git") ? (
            <div hidden={Boolean(dynamic) || tab !== "git"} className={styles.tabPane}>
              <GitTab
                key={`${hubId ?? ""}\0${session.id}\0${session.cwd ?? ""}`}
                session={session}
                active={!dynamic && tab === "git"}
              />
            </div>
          ) : null}
          {visited.has("tasks") ? (
            <div hidden={Boolean(dynamic) || tab !== "tasks"} className={styles.tabPane}>
              <TasksTab key={session.id} session={session} active={!dynamic && tab === "tasks"} />
            </div>
          ) : null}
          {!session.parent_id && childCount > 0 && visited.has("collab") ? (
            <div hidden={Boolean(dynamic) || tab !== "collab"} className={styles.tabPane}>
              <CollaborationTab key={session.id} session={session} />
            </div>
          ) : null}
          {dynamic ? (
            <div key="web" className={styles.tabPane}>
              <WebTab
                key={`${hubId ?? ""}\0${session.id}\0${dynamic.id}`}
                session={session}
                tab={dynamic}
                onCloseBrowser={() => void handleCloseBrowser()}
              />
            </div>
          ) : null}
        </div>
      </div>
    );
  },
  (prev, next) =>
    prev.narrow === next.narrow &&
    prev.panel === next.panel &&
    prev.session.id === next.session.id &&
    prev.session.cwd === next.session.cwd &&
    prev.session.parent_id === next.session.parent_id &&
    prev.session.archived === next.session.archived,
);
