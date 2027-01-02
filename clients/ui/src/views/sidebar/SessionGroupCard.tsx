// 侧栏项目分组卡片：承载分组折叠头、待处理优先级计数、整组归档与 PREVIEW=3 展开收起。

import { useMemo, type ReactNode, type RefObject } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, StatusDot, type DotTone } from "../../components/controls";
import { MenuItem } from "../../components/overlays";
import { homePath } from "../../lib/format";
import { openNewChat } from "../../state/actions";
import { attentionOf } from "../../state/triage";
import { needsUser, type Session } from "../../state/types";
import { childRowHeight } from "./ChildSessionRow";
import { copyText } from "../../state/ui";
import { PressMenu, usePressMenu } from "../PressMenu";
import { sessionRowHeight } from "./SessionRow";
import { SidebarVirtualList } from "./SidebarVirtualList";
import styles from "./SessionList.module.css";

const PREVIEW = 3;

export interface SessionGroup {
  key: string;
  name: string;
  dir: string | null;
  sessions: Session[];
}

/** 计算项目分组当前可见会话列表与每行前缀和偏移（供分组渲染与离屏滚动共用）。 */
export function buildGroupShownAndOffsets(
  group: SessionGroup,
  expanded: boolean,
  narrow: boolean,
  activeId: string | null,
  waitingCollabParents: ReadonlySet<string>,
  busyCollabParents: ReadonlySet<string>,
  childCountsByParent?: ReadonlyMap<string, number>,
): { shown: Session[]; rowOffsets: number[] } {
  const mustKeep = (s: Session) =>
    needsUser(s) ||
    waitingCollabParents.has(s.id) ||
    s.status === "running" ||
    busyCollabParents.has(s.id) ||
    Boolean(childCountsByParent?.get(s.id)) ||
    s.unread ||
    s.id === activeId;
  const shown = expanded
    ? group.sessions
    : group.sessions.filter((s, idx) => idx < PREVIEW || mustKeep(s));
  const rowOffsets = new Array<number>(shown.length + 1);
  let total = 0;
  rowOffsets[0] = 0;
  const kidH = childRowHeight(narrow);
  for (let i = 0; i < shown.length; i += 1) {
    const s = shown[i]!;
    const kids = childCountsByParent?.get(s.id) ?? 0;
    total += sessionRowHeight(narrow) + kids * kidH;
    rowOffsets[i + 1] = total;
  }
  return { shown, rowOffsets };
}

function summarizeGroupAttention(
  sessions: readonly Session[],
  waitingCollabParents: ReadonlySet<string>,
  busyCollabParents: ReadonlySet<string>,
): { tone: DotTone | null; count: number; title: string } {
  let waitCount = 0;
  let errCount = 0;
  let unreadCount = 0;
  let runCount = 0;
  for (const s of sessions) {
    const att = attentionOf(s, waitingCollabParents.has(s.id), busyCollabParents.has(s.id));
    if (att === "waiting") waitCount += 1;
    else if (att === "error") errCount += 1;
    else if (att === "unread") unreadCount += 1;
    else if (att === "running") runCount += 1;
  }
  const parts: string[] = [];
  if (waitCount > 0) parts.push(`${waitCount} 个待处理`);
  if (errCount > 0) parts.push(`${errCount} 个失败未读`);
  if (unreadCount > 0) parts.push(`${unreadCount} 个未读`);
  if (runCount > 0) parts.push(`${runCount} 个运行中`);
  const title = parts.join(" · ");
  if (waitCount > 0) return { tone: "waiting", count: waitCount, title };
  if (errCount > 0) return { tone: "error", count: errCount, title };
  if (unreadCount > 0) return { tone: "unread", count: unreadCount, title };
  if (runCount > 0) return { tone: "running", count: runCount, title };
  return { tone: null, count: 0, title: "" };
}

export function SessionGroupCard(props: {
  group: SessionGroup;
  closed: boolean;
  expanded: boolean;
  narrow: boolean;
  online: boolean;
  checkingArchive: boolean;
  activeId: string | null;
  waitingCollabParents: ReadonlySet<string>;
  busyCollabParents: ReadonlySet<string>;
  childCountsByParent?: ReadonlyMap<string, number>;
  scrollRef?: RefObject<HTMLDivElement | null>;
  onToggleClosed: (key: string, nextClosed: boolean) => void;
  onToggleExpanded: (key: string, nextExpanded: boolean) => void;
  onArchive: (group: SessionGroup) => void;
  renderRow: (session: Session) => ReactNode;
}) {
  const {
    group: g,
    closed: isClosed,
    expanded: isExpanded,
    waitingCollabParents,
    busyCollabParents,
  } = props;
  const menu = usePressMenu();
  const closeMenu = () => menu.setOpen(false);
  const { shown, rowOffsets } = useMemo(
    () =>
      buildGroupShownAndOffsets(
        g,
        isExpanded,
        props.narrow,
        props.activeId,
        waitingCollabParents,
        busyCollabParents,
        props.childCountsByParent,
      ),
    [
      g,
      isExpanded,
      props.narrow,
      props.activeId,
      waitingCollabParents,
      busyCollabParents,
      props.childCountsByParent,
    ],
  );
  const hasToggle = isExpanded ? g.sessions.length > PREVIEW : shown.length < g.sessions.length;
  const groupAttention = isClosed
    ? summarizeGroupAttention(g.sessions, waitingCollabParents, busyCollabParents)
    : { tone: null as DotTone | null, count: 0, title: "" };

  return (
    <div className={styles.groupCard} data-group-key={g.key}>
      <div className={isClosed ? styles.group : `${styles.group} ${styles.groupOpen}`}>
        <button
          type="button"
          aria-expanded={!isClosed}
          className={styles.groupMain}
          title={g.dir ?? undefined}
          onClick={() => props.onToggleClosed(g.key, !isClosed)}
          {...menu.bind}
        >
          <Icon name={isClosed ? "folder" : "chevD"} size={15} className={styles.groupIco} />
          <span className={styles.groupName}>{g.name}</span>
          {groupAttention.tone ? (
            <span className={styles.groupCount} title={groupAttention.title}>
              <StatusDot tone={groupAttention.tone} />
              <span>{groupAttention.count}</span>
            </span>
          ) : null}
        </button>
        {menu.open ? (
          <PressMenu title={g.dir ? homePath(g.dir) : g.name} label="项目操作" onClose={closeMenu}>
            <MenuItem
              icon="archive"
              disabled={!props.online || props.checkingArchive}
              label={`归档 ${g.sessions.length} 个会话`}
              onClick={() => {
                closeMenu();
                props.onArchive(g);
              }}
            />
            {g.dir ? (
              <MenuItem
                icon="copy"
                label="复制路径"
                onClick={() => {
                  closeMenu();
                  void copyText(g.dir ?? "", "已复制路径");
                }}
              />
            ) : null}
          </PressMenu>
        ) : null}
        <span className={styles.groupActs}>
          <IconButton
            size="row"
            className={styles.groupAct}
            disabled={!props.online}
            title="新建会话"
            onClick={() => openNewChat({ dir: g.dir, noDir: g.dir === null })}
          >
            <Icon name="plus" size={15} />
          </IconButton>
        </span>
      </div>
      {isClosed ? null : (
        <div className={styles.groupRows} data-group-rows="">
          {props.scrollRef ? (
            <SidebarVirtualList
              items={shown}
              rowHeight={sessionRowHeight(props.narrow)}
              offsets={rowOffsets}
              scrollRef={props.scrollRef}
              renderItem={(s) => props.renderRow(s)}
            />
          ) : (
            shown.map((s) => props.renderRow(s))
          )}
          {hasToggle ? (
            <button
              type="button"
              className={styles.more}
              onClick={() => props.onToggleExpanded(g.key, !isExpanded)}
            >
              {isExpanded ? "收起" : `更多 (${g.sessions.length - shown.length})`}
            </button>
          ) : null}
        </div>
      )}
    </div>
  );
}
