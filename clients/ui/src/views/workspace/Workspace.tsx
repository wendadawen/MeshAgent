// 右侧工作区（每个会话独立）：文件、Git、任务与宿主机真实浏览器实况（单层统一顶栏）。

import { memo, useEffect, useRef, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { CdpTargetInfo, PanelState, PanelTabItem, Session } from "../../state/types";
import {
  closeTab,
  DEFAULT_PANEL,
  selectTab,
  setNarrowView,
  syncWebTabs,
  togglePanel,
} from "../../state/ui";
import {
  closeCdpTab,
  ensureWebBrowser,
  listCdpTargets,
  onWorkspaceEvent,
} from "../../state/workspace";
import { FilesTab } from "./FilesTab";
import { GitTab } from "./GitTab";
import { TasksTab } from "./TasksTab";
import { WebTab } from "./WebTab";
import { createWebTab } from "./webViewport";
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
    const rootOwnerId = session.parent_id ?? session.id;
    const activeDynRef = useRef<HTMLDivElement | null>(null);
    const panelRef = useRef(panel);
    panelRef.current = panel;
    const knownPortRef = useRef<number | null>(null);
    const closingIdsRef = useRef<Set<string>>(new Set());
    const scopeRef = useRef({ hubId, sessionId: session.id });
    scopeRef.current = { hubId, sessionId: session.id };
    const [creatingWeb, setCreatingWeb] = useState(false);

    const livePort = panel.tabs.find((t) => t.cdpPort)?.cdpPort;
    if (livePort) knownPortRef.current = livePort;

    useEffect(() => {
      knownPortRef.current = panelRef.current.tabs.find((t) => t.cdpPort)?.cdpPort ?? null;
      closingIdsRef.current.clear();
      setCreatingWeb(false);
    }, [hubId, rootOwnerId, session.id]);

    const fixed: [string, string][] = [
      ["files", "文件"],
      ...(session.cwd ? [["git", "Git"] as [string, string]] : []),
      ["tasks", "任务"],
    ];
    const tab = panel.tab === "git" && !session.cwd ? "files" : panel.tab;
    const dynamic = panel.tabs.find((t) => t.id === tab);

    useEffect(() => {
      activeDynRef.current?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
    }, [tab]);

    // 订阅根会话 Chrome 页面变更事件：仅同步已有真实标签，绝不在空标签时自动补建空白页。
    useEffect(() => {
      let alive = true;
      let inFlight = false;
      let pendingFollow: string | null | undefined;

      const syncFromHub = async (followId: string | null) => {
        if (inFlight) {
          pendingFollow = followId;
          return;
        }
        inFlight = true;
        try {
          const cur = panelRef.current;
          const knownPort = cur.tabs.find((t) => t.cdpPort)?.cdpPort ?? knownPortRef.current;
          let port: number;
          let targets: CdpTargetInfo[];
          if (knownPort) {
            try {
              port = knownPort;
              targets = await listCdpTargets(knownPort, session.id);
            } catch {
              if (!followId) return;
              // 浏览器自愈重启后可能更换端口，且确实存在新活跃目标时才重新发现。
              const info = await ensureWebBrowser(session.id);
              port = info.port;
              targets = info.targets;
            }
          } else {
            if (!followId) return;
            const info = await ensureWebBrowser(session.id);
            port = info.port;
            targets = info.targets;
          }
          if (!alive) return;
          knownPortRef.current = port;
          const filtered = targets.filter((t) => !closingIdsRef.current.has(t.id));
          const viewingWeb = panelRef.current.tabs.some((t) => t.id === panelRef.current.tab);
          syncWebTabs(session.id, port, filtered, viewingWeb ? followId : null);
        } catch {
          // 瞬态刷新失败不打断用户当前页面
        } finally {
          inFlight = false;
          if (pendingFollow !== undefined && alive) {
            const nextFollow = pendingFollow;
            pendingFollow = undefined;
            void syncFromHub(nextFollow);
          }
        }
      };

      const off = onWorkspaceEvent((env) => {
        if (env.event.type === "web_targets_changed" && env.event.owner_id === rootOwnerId) {
          void syncFromHub(env.event.active_target_id);
        }
      });
      return () => {
        alive = false;
        off();
      };
    }, [rootOwnerId, session.id]);

    const handleCloseTab = (item: PanelTabItem) => {
      if (item.cdpPort) knownPortRef.current = item.cdpPort;
      closeTab(session.id, item.id);
      if (item.cdpPort && item.cdpTarget) {
        const targetId = item.cdpTarget.id;
        closingIdsRef.current.add(targetId);
        void closeCdpTab(item.cdpPort, targetId)
          .catch(() => undefined)
          .finally(() => {
            closingIdsRef.current.delete(targetId);
          });
      }
    };

    const handleNewWebTab = async () => {
      if (!connected || creatingWeb) return;
      const expectedHub = hubId;
      const expectedSession = session.id;
      const stillSame = () =>
        scopeRef.current.hubId === expectedHub && scopeRef.current.sessionId === expectedSession;
      setCreatingWeb(true);
      try {
        const existingTabs = panelRef.current.tabs;
        const existingPort = existingTabs.find((t) => t.cdpPort)?.cdpPort ?? knownPortRef.current;
        if (existingTabs.length === 0 || !existingPort) {
          const info = await ensureWebBrowser(expectedSession);
          if (!stillSame()) return;
          knownPortRef.current = info.port;
          if (info.targets.length > 0) {
            const active = info.targets[info.targets.length - 1]!;
            syncWebTabs(expectedSession, info.port, info.targets, active.id);
          } else {
            const created = await createWebTab(info.port, expectedSession, null);
            if (!stillSame()) return;
            syncWebTabs(expectedSession, info.port, [created], created.id);
          }
          return;
        }
        let port = existingPort;
        let created: CdpTargetInfo;
        try {
          created = await createWebTab(port, expectedSession, null);
        } catch {
          const info = await ensureWebBrowser(expectedSession);
          if (!stillSame()) return;
          port = info.port;
          created = await createWebTab(port, expectedSession, null);
        }
        if (!stillSame()) return;
        knownPortRef.current = port;
        const liveTargets = await listCdpTargets(port, expectedSession).catch(() =>
          existingTabs.map((t) => t.cdpTarget).filter((t): t is CdpTargetInfo => Boolean(t)),
        );
        if (!stillSame()) return;
        const merged = liveTargets.some((t) => t.id === created.id)
          ? liveTargets
          : [...liveTargets, created];
        syncWebTabs(expectedSession, port, merged, created.id);
      } catch (err) {
        if (stillSame()) reportError(err);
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
                      {t.cdpTarget ? (
                        <button
                          type="button"
                          className={styles.tabClose}
                          aria-label={`关闭 ${t.title}`}
                          onClick={() => handleCloseTab(t)}
                        >
                          <Icon name="x" size={11} />
                        </button>
                      ) : null}
                    </div>
                  );
                })}
              </div>
            ) : null}
            <div className={styles.addTabWrap}>
              <IconButton
                title="新建网页标签"
                disabled={!connected || creatingWeb}
                onClick={() => void handleNewWebTab()}
              >
                <Icon name="plus" size={14} />
              </IconButton>
            </div>
          </div>
          {props.narrow ? null : (
            <IconButton title="收起工作区" active onClick={() => togglePanel(session.id, false)}>
              <Icon name="panelR" />
            </IconButton>
          )}
        </div>
        <div className={styles.body}>
          <div key={dynamic ? "web" : tab} className={styles.tabPane}>
            {dynamic ? (
              <WebTab key={session.id} session={session} tab={dynamic} />
            ) : tab === "git" ? (
              <GitTab key={session.id} session={session} />
            ) : tab === "tasks" ? (
              <TasksTab key={session.id} session={session} />
            ) : (
              <FilesTab key={session.id} session={session} />
            )}
          </div>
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
