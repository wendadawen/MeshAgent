// 对话顶栏：返回 / 展开侧栏、可改名标题、路径、单一上下文与额度入口胶囊、搜索与工作区开关。

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { EditableText } from "../../components/EditableText";
import { Icon } from "../../components/Icon";
import { IconButton, ProgressBar } from "../../components/controls";
import { Popover } from "../../components/overlays";
import { rename, selectSession } from "../../state/actions";
import { registerBackHandler } from "../../state/back";
import { EMPTY_COLLAB, summarizeCollab } from "../../state/collaboration";
import { formatResetIn, limit, tailPath, titleOf, tokens, VENDOR_NAME } from "../../state/format";
import { usePrefs } from "../../state/prefs";
import { useSession, useTriageSummary } from "../../state/selectors";
import { useMesh } from "../../state/store";
import type { Session } from "../../state/types";
import { copyText, setNarrowView, togglePanel, togglePanelMaximized } from "../../state/ui";
import { useDismiss, useNow } from "../hooks";
import { CollaborationPopover } from "./Collaboration";
import { resolveSessionQuota } from "./QuotaPopover";
import { SessionInfo } from "./SessionInfo";
import styles from "./TopBar.module.css";

/** 上限为 0 表示尚未接入，只显示已用量。 */
export function contextText(session: Session): string {
  const used = session.context_used === null ? "—" : tokens(session.context_used);
  return session.context_limit > 0 ? `${used} / ${limit(session.context_limit)}` : used;
}

export function contextPercent(session: Session): number | null {
  return session.context_limit > 0 && session.context_used !== null
    ? (session.context_used / session.context_limit) * 100
    : null;
}

/** 独立叶节点持有额度倒计时时钟，避免每 60s 牵连整条顶栏重绘。 */
const ContextQuotaButton = memo(function ContextQuotaButton(props: {
  session: Session;
  narrow: boolean;
  open: boolean;
  onToggle: () => void;
}) {
  const { session } = props;
  const quotas = useMesh((s) => s.quotas);
  const quota = resolveSessionQuota(quotas, session.provider, session.model);
  const now = useNow(!props.narrow && quota?.resetsAt != null ? 60_000 : null);
  const ctx = contextText(session);
  const pct = contextPercent(session);
  const quotaReset = quota ? formatResetIn(quota.resetsAt, now) : null;
  const quotaDepletedWithAlt = Boolean(quota && quota.remaining === 0 && quota.hasOtherAvailable);
  const quotaDotTone =
    quota && quota.remaining <= 5
      ? styles.quotaDotErr
      : quota && quota.remaining <= 20
        ? styles.quotaDotWarn
        : null;
  const quotaNote = quota
    ? quotaDepletedWithAlt
      ? `${VENDOR_NAME[session.provider]} · ${quota.shortTag} 已用尽 · 其他可用`
      : quota.remaining === 0
        ? `${VENDOR_NAME[session.provider]} · ${quota.shortTag} 已用尽${quotaReset ? ` · ${quotaReset}` : ""}`
        : `${VENDOR_NAME[session.provider]} · ${quota.shortTag} 剩余 ${quota.remaining}%${quotaReset ? ` · ${quotaReset}` : ""}`
    : "";
  const ctxTitle = quotaNote ? `上下文 ${ctx} · ${quotaNote}` : `上下文 ${ctx}`;

  return (
    <button
      type="button"
      className={props.open ? `${styles.ctx} ${styles.ctxOn}` : styles.ctx}
      title={ctxTitle}
      aria-label={`会话与额度，${ctxTitle}`}
      aria-expanded={props.open}
      onClick={props.onToggle}
    >
      {pct === null ? null : (
        <span className={styles.ctxBar}>
          <ProgressBar percent={pct} variant="thin" warnAt={70} />
        </span>
      )}
      <span>{props.narrow && pct !== null ? `${Math.round(pct)}%` : ctx}</span>
      {quotaDotTone ? (
        <span className={`${styles.quotaDot} ${quotaDotTone}`} aria-hidden="true" />
      ) : null}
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
  }) {
    const { session } = props;
    const [infoOpen, setInfoOpen] = useState(false);
    const [collabOpen, setCollabOpen] = useState(false);
    const [editingTitle, setEditingTitle] = useState(false);
    const [cancelTitleTick, setCancelTitleTick] = useState(0);
    const infoRef = useRef<HTMLDivElement>(null);
    const collabRef = useRef<HTMLDivElement>(null);
    const panelOpen = useMesh((s) => s.panels[session.id]?.open ?? false);
    const panelMaximized = usePrefs((s) => s.panelMaximized);
    const triage = useTriageSummary(session.id);
    const parent = useSession(session.parent_id);
    const collabChildren = useMesh((s) =>
      !session.parent_id ? (s.collabs[session.id] ?? EMPTY_COLLAB) : EMPTY_COLLAB,
    );
    const sessionChildCount = useMesh((s) =>
      !session.parent_id
        ? s.sessions.reduce((n, x) => n + (x.parent_id === session.id ? 1 : 0), 0)
        : 0,
    );
    const childCount = Math.max(collabChildren.length, sessionChildCount);
    const collabStats = useMemo(() => summarizeCollab(collabChildren), [collabChildren]);
    const collabDotTone =
      collabStats.waiting > 0
        ? styles.quotaDotWarn
        : collabStats.running > 0 || collabStats.preparing > 0
          ? styles.collabDotActive
          : null;
    const closeInfo = useCallback(() => setInfoOpen(false), []);
    const closeCollab = useCallback(() => setCollabOpen(false), []);
    useDismiss(infoRef, infoOpen, closeInfo);
    useDismiss(collabRef, collabOpen, closeCollab);

    useEffect(() => {
      setInfoOpen(false);
      setCollabOpen(false);
    }, [session.id]);

    useEffect(() => {
      if (!editingTitle) return;
      return registerBackHandler(() => {
        setCancelTitleTick((n) => n + 1);
        return true;
      });
    }, [editingTitle]);
    const toggleInfo = useCallback(() => {
      setCollabOpen(false);
      setInfoOpen((v) => !v);
    }, []);

    const triageChipCls =
      triage.topLevel === "waiting"
        ? `${styles.triageChip} ${styles.triageWait}`
        : triage.topLevel === "error"
          ? `${styles.triageChip} ${styles.triageErr}`
          : `${styles.triageChip} ${styles.triageUnread}`;

    return (
      <header className={styles.top}>
        {props.narrow ? (
          <IconButton title="返回" onClick={() => setNarrowView("list")}>
            <Icon name="back" />
          </IconButton>
        ) : props.collapsed ? (
          <IconButton title="展开侧栏" onClick={props.onExpand}>
            <Icon name="sidebar" />
          </IconButton>
        ) : null}

        {triage.count > 0 && triage.next ? (
          <button
            type="button"
            className={styles.triagePill}
            title={`跳到下一待处理：${titleOf(triage.next.session)}`}
            aria-label={`待处理 ${triage.count}，跳到下一待处理会话`}
            onClick={() => selectSession(triage.next!.session.id)}
          >
            <span className={triageChipCls}>
              <span className={styles.triageDot} aria-hidden="true" />
              <span>{props.narrow ? triage.count : `待处理 ${triage.count}`}</span>
            </span>
          </button>
        ) : null}

        <div className={styles.titleWrap}>
          <EditableText
            value={titleOf(session)}
            onCommit={(next) => void rename(session.id, next)}
            className={styles.title}
            inputClassName={styles.titleInput}
            cancelTick={cancelTitleTick}
            onEditingChange={setEditingTitle}
          />
          {session.cwd ? (
            <button
              type="button"
              className={styles.path}
              title={session.cwd}
              onClick={() => copyText(session.cwd!, "已复制路径")}
            >
              {tailPath(session.cwd, 3)}
            </button>
          ) : null}
        </div>

        <div className={styles.right}>
          {session.parent_id ? (
            <button
              type="button"
              className={styles.ctx}
              title={parent ? `返回主会话：${titleOf(parent)}` : "返回主会话"}
              aria-label="返回主会话"
              onClick={() => selectSession(session.parent_id!)}
            >
              <Icon name="back" size={12} />
              <span>{props.narrow ? "主会话" : "返回主会话"}</span>
            </button>
          ) : childCount > 0 ? (
            <div className={styles.anchor} ref={collabRef}>
              <button
                type="button"
                className={collabOpen ? `${styles.ctx} ${styles.ctxOn}` : styles.ctx}
                title={`查看子会话（${childCount}）`}
                aria-label={`子会话（${childCount}）`}
                aria-expanded={collabOpen}
                onClick={() => {
                  setInfoOpen(false);
                  setCollabOpen((v) => !v);
                }}
              >
                <Icon name="branch" size={12} />
                <span>{props.narrow ? `${childCount}` : `子会话 ${childCount}`}</span>
                {collabDotTone ? (
                  <span className={`${styles.quotaDot} ${collabDotTone}`} aria-hidden="true" />
                ) : null}
              </button>
              {collabOpen ? (
                <Popover
                  placement="below-end"
                  mobileSheet
                  sheetTitle="子会话"
                  onDismiss={closeCollab}
                  className={styles.collabPop}
                >
                  <CollaborationPopover session={session} onClose={closeCollab} />
                </Popover>
              ) : null}
            </div>
          ) : null}

          <div className={styles.anchor} ref={infoRef}>
            <ContextQuotaButton
              session={session}
              narrow={props.narrow}
              open={infoOpen}
              onToggle={toggleInfo}
            />
            {infoOpen ? (
              <Popover
                placement="below-end"
                mobileSheet
                sheetTitle="会话与额度"
                onDismiss={closeInfo}
                className={styles.info}
              >
                <SessionInfo session={session} onClose={closeInfo} />
              </Popover>
            ) : null}
          </div>

          <div className={styles.iconGroup}>
            {props.onToggleSearch ? (
              <IconButton
                title="搜索当前会话"
                active={Boolean(props.searchOpen)}
                onClick={props.onToggleSearch}
              >
                <Icon name="search" size={15} />
              </IconButton>
            ) : null}
            {!props.narrow && panelOpen ? (
              <IconButton
                title={panelMaximized ? "还原工作区" : "最大化工作区"}
                active={panelMaximized}
                onClick={() => togglePanelMaximized(session.id)}
              >
                <Icon name={panelMaximized ? "collapseAll" : "maximize"} size={14} />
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
    prev.session.id === next.session.id &&
    prev.session.parent_id === next.session.parent_id &&
    prev.session.archived === next.session.archived &&
    prev.session.title === next.session.title &&
    prev.session.cwd === next.session.cwd &&
    prev.session.provider === next.session.provider &&
    prev.session.model === next.session.model &&
    prev.session.status === next.session.status &&
    prev.session.process_alive === next.session.process_alive &&
    prev.session.effort === next.session.effort &&
    prev.session.fast === next.session.fast &&
    prev.session.thinking === next.session.thinking &&
    prev.session.context_tier === next.session.context_tier &&
    prev.session.auto_compact_threshold === next.session.auto_compact_threshold &&
    prev.session.context_used === next.session.context_used &&
    prev.session.context_limit === next.session.context_limit,
);
