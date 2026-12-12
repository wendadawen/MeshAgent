// 右侧工作区（每个会话独立）：文件、Git、任务与宿主机真实浏览器实况（单层统一顶栏）。

import { useEffect, useRef } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import { reportError } from "../../state/errors";
import { useActiveSession } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { PanelState, PanelTabItem, Session } from "../../state/types";
import {
  addWebTab,
  closeTab,
  DEFAULT_PANEL,
  selectTab,
  setNarrowView,
  syncWebTabs,
  togglePanel,
} from "../../state/ui";
import {
  closeCdpTab,
  createCdpTab,
  ensureWebBrowser,
  listCdpTargets,
  onWorkspaceEvent,
} from "../../state/workspace";
import { FilesTab } from "./FilesTab";
import { GitTab } from "./GitTab";
import { TasksTab } from "./TasksTab";
import { WebTab } from "./WebTab";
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

function Panel(props: { session: Session; panel: PanelState; narrow: boolean }) {
  const { session, panel } = props;
  const rootOwnerId = session.parent_id ?? session.id;
  const activeDynRef = useRef<HTMLDivElement | null>(null);
  const panelRef = useRef(panel);
  panelRef.current = panel;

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

  // 订阅根会话 Chrome 页面变更事件：Agent 后台打开/跳转/关闭网页时直接同步到工作区顶栏。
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
        const knownPort = cur.tabs.find((t) => t.cdpPort)?.cdpPort;
        let port: number;
        let targets;
        if (knownPort) {
          try {
            port = knownPort;
            targets = await listCdpTargets(knownPort, session.id);
          } catch {
            // 浏览器自愈重启后可能更换端口，自动回退重新发现。
            const info = await ensureWebBrowser(session.id);
            port = info.port;
            targets = info.targets;
          }
        } else {
          const info = await ensureWebBrowser(session.id);
          port = info.port;
          targets = info.targets;
        }
        if (!alive) return;
        const viewingWeb = panelRef.current.tabs.some((t) => t.id === panelRef.current.tab);
        syncWebTabs(session.id, port, targets, viewingWeb ? followId : null);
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
    if (item.cdpPort && item.cdpTarget) {
      void closeCdpTab(item.cdpPort, item.cdpTarget.id).catch(() => undefined);
    }
    closeTab(session.id, item.id);
  };

  const handleAddWebTab = () => {
    const curTabs = panelRef.current.tabs;
    const knownPort = curTabs.find((t) => t.cdpPort)?.cdpPort;
    if (knownPort) {
      void (async () => {
        try {
          let targetPort = knownPort;
          let created;
          try {
            created = await createCdpTab(targetPort, null, session.id);
          } catch {
            // 浏览器重启后端口可能变化，自动重新发现并创建新标签。
            const info = await ensureWebBrowser(session.id);
            targetPort = info.port;
            created = await createCdpTab(targetPort, null, session.id);
          }
          const latest = await listCdpTargets(targetPort, session.id).catch(() => [created]);
          const merged = latest.some((t) => t.id === created.id) ? latest : [...latest, created];
          syncWebTabs(session.id, targetPort, merged, created.id);
        } catch (err) {
          reportError(err);
        }
      })();
      return;
    }
    const placeholder = curTabs.find((t) => !t.cdpTarget);
    if (placeholder) {
      selectTab(session.id, placeholder.id);
    } else {
      addWebTab(session.id);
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
          <IconButton title="新建网页标签" onClick={handleAddWebTab}>
            <Icon name="plus" size={15} />
          </IconButton>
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
}
