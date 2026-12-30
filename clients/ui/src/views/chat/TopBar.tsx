// 对话顶栏：返回 / 展开侧栏、可改名标题、路径、单一上下文入口胶囊、搜索与工作区开关。

import { memo, useCallback, useEffect, useRef, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { IconButton, StatusDot, type DotTone } from "../../components/controls";
import { Popover } from "../../components/overlays";
import { markSessionRead, rename, selectSession } from "../../state/actions";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { clearNotificationTarget } from "../../state/notificationTarget";
import { limit, safeBidiText, tailPath, titleOf, tokens } from "../../lib/format";
import { usePrefs } from "../../state/prefs";
import { useSession } from "../../state/selectors";
import { sessionById } from "../../state/sessionIndex";
import { useTriageSummary } from "../../state/triage";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { copyText, setNarrowView, togglePanel } from "../../state/ui";
import { useDismiss } from "../hooks";
import { SessionInfo } from "./SessionInfo";
import styles from "./TopBar.module.css";

/** 上限为 0 表示尚未接入，只显示已用量；负数或非有限数值均钳制保护。 */
export function contextText(session: Session): string {
  const rawUsed = session.context_used;
  const used = rawUsed === null || !Number.isFinite(rawUsed) ? "—" : tokens(Math.max(0, rawUsed));
  const lim = Number.isFinite(session.context_limit) ? session.context_limit : 0;
  return lim > 0 ? `${used} / ${limit(lim)}` : used;
}

export function contextPercent(session: Session): number | null {
  if (
    session.context_used === null ||
    !Number.isFinite(session.context_used) ||
    !Number.isFinite(session.context_limit) ||
    session.context_limit <= 0
  ) {
    return null;
  }
  const pct = (Math.max(0, session.context_used) / session.context_limit) * 100;
  return Number.isFinite(pct) ? Math.min(100, pct) : null;
}

const CTX_RING_R = 5.2;
const CTX_RING_C = 2 * Math.PI * CTX_RING_R;

const ContextButton = memo(function ContextButton(props: {
  session: Session;
  narrow: boolean;
  open: boolean;
  onToggle: () => void;
}) {
  const { session } = props;
  const ctx = contextText(session);
  const pct = contextPercent(session);
  const ctxTitle = `上下文 ${ctx}`;
  const clamped = pct === null ? 0 : Math.max(0, Math.min(100, pct));
  const ringTone =
    pct !== null && pct >= 90
      ? styles.ctxRingErr
      : pct !== null && pct >= 75
        ? styles.ctxRingWarn
        : styles.ctxRingIdle;

  return (
    <button
      type="button"
      className={props.open ? `${styles.ctx} ${styles.ctxOn}` : styles.ctx}
      title={ctxTitle}
      aria-label={`会话信息，${ctxTitle}`}
      aria-expanded={props.open}
      onClick={props.onToggle}
    >
      {pct === null ? null : (
        <svg
          className={`${styles.ctxRing} ${ringTone}`}
          width={14}
          height={14}
          viewBox="0 0 14 14"
          aria-hidden="true"
        >
          <circle className={styles.ctxRingTrack} cx="7" cy="7" r={CTX_RING_R} />
          {clamped > 0 ? (
            <circle
              className={styles.ctxRingFill}
              cx="7"
              cy="7"
              r={CTX_RING_R}
              strokeDasharray={CTX_RING_C}
              strokeDashoffset={CTX_RING_C * (1 - clamped / 100)}
              transform="rotate(-90 7 7)"
            />
          ) : null}
        </svg>
      )}
      <span>{props.narrow && pct !== null ? `${Math.round(pct)}%` : ctx}</span>
    </button>
  );
});

const TriagePill = memo(function TriagePill(props: {
  sessionId: string;
  narrow: boolean;
  onBeforeSelect: () => void;
}) {
  const triage = useTriageSummary(props.sessionId);
  if (triage.count === 0 || !triage.next) return null;
  const triageChipCls =
    triage.topLevel === "waiting"
      ? `${styles.triageChip} ${styles.triageWait}`
      : triage.topLevel === "error"
        ? `${styles.triageChip} ${styles.triageErr}`
        : `${styles.triageChip} ${styles.triageUnread}`;

  return (
    <button
      type="button"
      className={styles.triagePill}
      title={`跳到下一待处理：${titleOf(triage.next.session)}`}
      aria-label={`待处理 ${triage.count}，跳到下一待处理会话`}
      onClick={() => {
        props.onBeforeSelect();
        selectSession(triage.next!.session.id);
      }}
    >
      <span className={triageChipCls}>
        <span className={styles.triageDot} aria-hidden="true" />
        <span>{props.narrow ? triage.count : `待处理 ${triage.count}`}</span>
      </span>
    </button>
  );
});

export const TopBar = memo(
  function TopBar(props: {
    session: Session;
    narrow: boolean;
    collapsed: boolean;
    onExpand: () => void;
    searchOpen?: boolean;
    onToggleSearch?: () => void;
    collabRailActiveCount?: number;
    onOpenCollabRail?: () => void;
  }) {
    const { session } = props;
    const [infoOpen, setInfoOpen] = useState(false);
    const [editingTitle, setEditingTitle] = useState(false);
    const [cancelTitleTick, setCancelTitleTick] = useState(0);
    const infoRef = useRef<HTMLDivElement>(null);
    const narrowRef = useRef(props.narrow);
    narrowRef.current = props.narrow;
    const hubId = useMesh((s) => s.hubId);
    const connected = useMesh((s) => s.connection.state === "connected");
    const panelOpen = useMesh((s) => s.panels[session.id]?.open ?? false);
    const narrowView = useMesh((s) => s.narrowView);
    const panelMaximized = usePrefs((s) => s.panelMaximized);
    const viewCovered = props.narrow ? narrowView !== "chat" : panelOpen && panelMaximized;
    const parent = useSession(session.parent_id);
    const closeInfo = useCallback(() => setInfoOpen(false), []);
    useDismiss(infoRef, infoOpen, closeInfo);

    useEffect(() => {
      setInfoOpen(false);
      setEditingTitle(false);
      setCancelTitleTick((n) => n + 1);
    }, [session.id]);

    useEffect(() => {
      if (!viewCovered) return;
      setInfoOpen(false);
      if (editingTitle) {
        setEditingTitle(false);
        setCancelTitleTick((n) => n + 1);
      }
    }, [viewCovered, editingTitle]);

    useEffect(() => {
      if (!session.archived || !editingTitle) return;
      setEditingTitle(false);
      setCancelTitleTick((n) => n + 1);
    }, [session.archived, editingTitle]);

    useEffect(() => {
      if (!editingTitle) return;
      return registerBackHandler(() => {
        if (narrowRef.current && useMesh.getState().narrowView !== "chat") return false;
        setCancelTitleTick((n) => n + 1);
        return true;
      }, BACK_PRIORITY.overlay);
    }, [editingTitle]);
    const toggleInfo = useCallback(() => {
      setInfoOpen((v) => !v);
    }, []);
    const markVisibleRead = useCallback(() => {
      const s = useMesh.getState();
      if (
        s.mode !== "chat" ||
        s.activeId !== session.id ||
        (props.narrow && s.narrowView !== "chat") ||
        s.dialog ||
        s.lightbox
      ) {
        return;
      }
      if (
        s.notificationTarget &&
        (s.notificationTarget.sessionId !== session.id || Boolean(s.timelines[session.id]?.loaded))
      ) {
        clearNotificationTarget();
      }
      void markSessionRead(session.id);
    }, [session.id, props.narrow]);

    const hasParent = Boolean(parent);
    const parentTitle = parent ? safeBidiText(titleOf(parent)) : "";
    const parentBackTitle = parent ? `返回主会话：${parentTitle}` : "返回主会话";
    const parentTone: DotTone = !parent
      ? "idle"
      : parent.status === "waiting_approval"
        ? "waiting"
        : parent.status === "running"
          ? "running"
          : parent.status === "error" && !parent.archived
            ? "error"
            : parent.unread && !parent.archived
              ? "unread"
              : "idle";
    const commitHubId = hubId;
    const rawSessionTitle = titleOf(session);
    const safeSessionTitle = safeBidiText(rawSessionTitle);
    const safeCwd = session.cwd ? safeBidiText(session.cwd) : null;
    const safeCwdTail = session.cwd ? safeBidiText(tailPath(session.cwd, 3)) : null;
    const navigateBack = () => {
      markVisibleRead();
      const s = useMesh.getState();
      if (session.parent_id && sessionById(s.sessions, session.parent_id)) {
        selectSession(session.parent_id);
      } else {
        setNarrowView("list");
      }
    };

    return (
      <header className={styles.top} onPointerDownCapture={markVisibleRead}>
        {props.narrow ? (
          <IconButton
            title={hasParent ? parentBackTitle : "返回"}
            aria-label={hasParent ? "返回主会话" : "返回"}
            onClick={navigateBack}
          >
            <Icon name="back" />
          </IconButton>
        ) : props.collapsed ? (
          <IconButton title="展开侧栏" onClick={props.onExpand}>
            <Icon name="sidebar" />
          </IconButton>
        ) : null}

        {props.narrow || props.collapsed ? (
          <TriagePill
            sessionId={session.id}
            narrow={props.narrow}
            onBeforeSelect={markVisibleRead}
          />
        ) : null}

        <div className={styles.titleWrap}>
          {!props.narrow && hasParent ? (
            <>
              <button
                type="button"
                className={styles.parentCrumb}
                title={parentBackTitle}
                aria-label="返回主会话"
                onClick={navigateBack}
              >
                {parentTone !== "idle" ? <StatusDot tone={parentTone} /> : null}
                <span className={styles.parentCrumbName}>
                  <bdi>{parentTitle}</bdi>
                </span>
              </button>
              <span className={styles.crumbSep} aria-hidden="true">
                /
              </span>
            </>
          ) : null}
          <EditableText
            key={`${commitHubId ?? "none"}:${session.id}`}
            value={rawSessionTitle}
            displayValue={safeSessionTitle}
            disabled={!connected || session.archived}
            onCommit={(next) => {
              const s = useMesh.getState();
              if (s.hubId !== commitHubId || s.connection.state !== "connected") return;
              if (sessionById(s.sessions, session.id)?.archived) return;
              void rename(session.id, next);
            }}
            className={
              !props.narrow && hasParent ? `${styles.title} ${styles.titleChild}` : styles.title
            }
            inputClassName={styles.titleInput}
            cancelTick={cancelTitleTick}
            onEditingChange={setEditingTitle}
          />
          {safeCwd && safeCwdTail ? (
            <button
              type="button"
              className={styles.path}
              title={safeCwd}
              onClick={() => copyText(session.cwd!, "已复制路径")}
            >
              <bdi>{safeCwdTail}</bdi>
            </button>
          ) : null}
        </div>

        <div className={styles.right}>
          <div className={styles.anchor} ref={infoRef}>
            <ContextButton
              session={session}
              narrow={props.narrow}
              open={infoOpen}
              onToggle={toggleInfo}
            />
            {infoOpen ? (
              <Popover
                placement="below-end"
                mobileSheet
                sheetTitle="会话信息"
                onDismiss={closeInfo}
                className={styles.info}
              >
                <SessionInfo session={session} onClose={closeInfo} />
              </Popover>
            ) : null}
          </div>

          <div className={styles.iconGroup}>
            {props.onOpenCollabRail ? (
              <button
                type="button"
                className={styles.ctx}
                title="展开右侧协作栏"
                aria-label="展开右侧协作栏"
                onClick={props.onOpenCollabRail}
              >
                <Icon name="spark" size={13} />
                <span>
                  {props.collabRailActiveCount && props.collabRailActiveCount > 0
                    ? `协作 ${props.collabRailActiveCount}`
                    : "协作"}
                </span>
              </button>
            ) : null}
            {props.onToggleSearch ? (
              <IconButton
                title="搜索当前会话"
                active={Boolean(props.searchOpen)}
                data-chat-search-toggle=""
                onClick={props.onToggleSearch}
              >
                <Icon name="search" size={15} />
              </IconButton>
            ) : null}
            {props.narrow || !panelOpen ? (
              <IconButton title="展开工作区" onClick={() => togglePanel(session.id, props.narrow)}>
                <Icon name="panelR" />
              </IconButton>
            ) : null}
          </div>
        </div>
      </header>
    );
  },
  (prev, next) =>
    prev.narrow === next.narrow &&
    prev.collapsed === next.collapsed &&
    prev.searchOpen === next.searchOpen &&
    prev.onExpand === next.onExpand &&
    prev.onToggleSearch === next.onToggleSearch &&
    prev.collabRailActiveCount === next.collabRailActiveCount &&
    prev.onOpenCollabRail === next.onOpenCollabRail &&
    prev.session.id === next.session.id &&
    prev.session.parent_id === next.session.parent_id &&
    prev.session.title === next.session.title &&
    prev.session.cwd === next.session.cwd &&
    prev.session.context_used === next.session.context_used &&
    prev.session.context_limit === next.session.context_limit &&
    prev.session.archived === next.session.archived,
);
