// 宽屏对话右侧协作与后台任务常驻栏：直接复用协作列表与任务面板，零重复状态与网络请求。

import { lazy, memo, Suspense, useCallback, useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import {
  EMPTY_COLLAB,
  isCollabAllSettledAndHandled,
  summarizeCollab,
} from "../../state/collabModel";
import { usePrefs } from "../../state/prefs";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { useWideCollabRail } from "../hooks";
import { CollaborationTab } from "./Collaboration";
import styles from "./ChatCollabRail.module.css";

const TasksTab = lazy(() => import("../workspace/TasksTab").then((m) => ({ default: m.TasksTab })));

type RailTab = "collab" | "tasks";

/** 宽屏（≥1440px）对话右侧协作栏可见性与折叠开关：工作区关闭且会话存在协作子会话时自动承接。 */
export function useChatCollabRail(session: Session, narrow: boolean) {
  const wideCollabRail = useWideCollabRail();
  const panelOpen = useMesh((s) => s.panels[session.id]?.open ?? false);
  const collabChildren = useMesh((s) =>
    session.parent_id ? EMPTY_COLLAB : (s.collabs[session.id] ?? EMPTY_COLLAB),
  );
  const collabRailCollapsed = usePrefs((s) => s.collabRailCollapsed);
  const [manualRailOpen, setManualRailOpen] = useState(false);
  const hasCollab = !session.parent_id && collabChildren.length > 0;
  const hasActiveCollab = hasCollab && !isCollabAllSettledAndHandled(collabChildren);
  const canShow = !narrow && wideCollabRail && !panelOpen && hasCollab;
  const visible = canShow && (hasActiveCollab ? !collabRailCollapsed : manualRailOpen);
  const activeCount = useMemo(() => {
    if (!hasActiveCollab) return 0;
    const st = summarizeCollab(collabChildren);
    return st.running + st.waiting + st.watching + st.preparing;
  }, [hasActiveCollab, collabChildren]);

  const open = useCallback(() => {
    setManualRailOpen(true);
    usePrefs.getState().set({ collabRailCollapsed: false });
  }, []);
  const collapse = useCallback(() => {
    setManualRailOpen(false);
    usePrefs.getState().set({ collabRailCollapsed: true });
  }, []);

  return { canShow, visible, activeCount, open, collapse };
}

export const ChatCollabRail = memo(function ChatCollabRail(props: {
  session: Session;
  active: boolean;
  onCollapse: () => void;
}) {
  const { session, active, onCollapse } = props;
  const [tab, setTab] = useState<RailTab>("collab");
  const children = useMesh((s) =>
    session.parent_id ? EMPTY_COLLAB : (s.collabs[session.id] ?? EMPTY_COLLAB),
  );
  const stats = useMemo(() => summarizeCollab(children), [children]);
  const liveCount = stats.running + stats.waiting + stats.watching + stats.preparing;

  return (
    <aside className={styles.rail} aria-label="协作与任务侧栏" data-collab-rail="">
      <div className={styles.head}>
        <div className={styles.tabs} role="tablist" aria-label="协作侧栏切换">
          <button
            type="button"
            role="tab"
            aria-selected={tab === "collab"}
            className={tab === "collab" ? `${styles.tab} ${styles.tabOn}` : styles.tab}
            onClick={() => setTab("collab")}
          >
            <span>协作</span>
            {liveCount > 0 ? (
              <span className={styles.liveCount}>
                <span className={styles.liveDot} aria-hidden="true" />
                {liveCount}
              </span>
            ) : children.length > 0 ? (
              <span className={styles.mutedCount}>{children.length}</span>
            ) : null}
          </button>
          <button
            type="button"
            role="tab"
            aria-selected={tab === "tasks"}
            className={tab === "tasks" ? `${styles.tab} ${styles.tabOn}` : styles.tab}
            onClick={() => setTab("tasks")}
          >
            <span>任务</span>
            {stats.watching > 0 ? (
              <span className={styles.mutedCount}>{stats.watching}</span>
            ) : null}
          </button>
        </div>
        <IconButton size="sm" title="收起协作栏" aria-label="收起协作栏" onClick={onCollapse}>
          <Icon name="x" size={13} />
        </IconButton>
      </div>
      <div className={styles.body}>
        {tab === "collab" ? (
          <CollaborationTab session={session} active={active} hideHead />
        ) : (
          <Suspense fallback={null}>
            <TasksTab session={session} active={active} />
          </Suspense>
        )}
      </div>
    </aside>
  );
});
