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
import { sessionById } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { useWideCollabRail } from "../hooks";
import { CollaborationTab } from "./Collaboration";
import styles from "./ChatCollabRail.module.css";

const TasksTab = lazy(() => import("../workspace/TasksTab").then((m) => ({ default: m.TasksTab })));

type RailTab = "collab" | "tasks";

/** 宽屏（≥1440px）对话右侧家族协作栏可见性与开关：主会话与任一子代理均常驻承接，零折返切换。 */
export function useChatCollabRail(session: Session, narrow: boolean) {
  const wideCollabRail = useWideCollabRail();
  const panelOpen = useMesh((s) => s.panels[session.id]?.open ?? false);
  const rootId = session.parent_id ?? session.id;
  const collabChildren = useMesh((s) => s.collabs[rootId] ?? EMPTY_COLLAB);
  const hasDirectChild = useMesh((s) => s.sessions.some((x) => x.parent_id === rootId));
  const collabRailCollapsed = usePrefs((s) => s.collabRailCollapsed);
  const [manualRailOpen, setManualRailOpen] = useState(false);
  const isChildView = Boolean(session.parent_id);
  const hasCollab = collabChildren.length > 0 || hasDirectChild;
  const hasActiveCollab =
    collabChildren.length > 0 ? !isCollabAllSettledAndHandled(collabChildren) : hasDirectChild;
  const canShow = !narrow && wideCollabRail && !panelOpen && hasCollab;
  // 身处子代理对话中或存在未结清协作时默认展开右侧家族栏，方便在主会话与兄弟子代理之间一键互切。
  const visible =
    canShow && (isChildView || hasActiveCollab ? !collabRailCollapsed : manualRailOpen);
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
  const rootId = session.parent_id ?? session.id;
  const rootSession = useMesh((s) =>
    session.parent_id ? (sessionById(s.sessions, session.parent_id) ?? session) : session,
  );
  const children = useMesh((s) => s.collabs[rootId] ?? EMPTY_COLLAB);
  const fallbackChildCount = useMesh((s) =>
    children.length > 0 ? children.length : s.sessions.filter((x) => x.parent_id === rootId).length,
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
              <span className={styles.count}>{liveCount}</span>
            ) : fallbackChildCount > 0 ? (
              <span className={styles.count}>{fallbackChildCount}</span>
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
            {stats.watching > 0 ? <span className={styles.count}>{stats.watching}</span> : null}
          </button>
        </div>
        <IconButton
          size="sm"
          className={styles.closeBtn}
          title="收起协作栏"
          aria-label="收起协作栏"
          onClick={onCollapse}
        >
          <Icon name="x" size={12} />
        </IconButton>
      </div>
      <div className={styles.body}>
        {tab === "collab" ? (
          <CollaborationTab
            session={rootSession}
            activeSessionId={session.id}
            active={active}
            hideHead
            minimal
          />
        ) : (
          <Suspense fallback={null}>
            <TasksTab session={session} active={active} />
          </Suspense>
        )}
      </div>
    </aside>
  );
});
