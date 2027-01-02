// 输入舱上方的停靠待决区：集中展示当前会话与直属子会话的待审批/待提问，支持原地批准、切题与折叠。

import {
  memo,
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { ApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import type { QuestionAnswer } from "../../protocol";
import { answer, decide, selectSession } from "../../state/actions";
import { capabilities, currentHubEpoch, isHubEpoch } from "../../state/connection";
import { reportError } from "../../state/errors";
import { loadPending } from "../../state/hubActions";
import { useQuestionDraft } from "../../state/questionDrafts";
import { isInteractive } from "../../state/reconnectGrace";
import { sessionById, sessionGroups } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import type { PendingItem, QuestionPart, Session } from "../../state/types";
import {
  EMPTY_STRING_SET,
  encodeChildDigest,
  inspectTimelineDecisions,
  parseChildDigest,
  pendingItemToDocked,
  type ChildDigestEntry,
  type DockedDecisionItem,
} from "./decisionDockModel";
import { forgetScrollPosition } from "./scrollMemory";
import styles from "./DecisionDock.module.css";

let sourceTargetSeq = 1_000_000;

const DockedQuestionItem = memo(function DockedQuestionItem(props: {
  hubId: string | null;
  item: DockedDecisionItem & { part: QuestionPart };
  disabled: boolean;
  enableHotkeys: boolean;
  altKeyLabel: string;
  onOpenSource?: () => void;
  onCollapse: () => void;
  onSubmitAnswer: (
    sessionId: string,
    requestId: string,
    isChildSource: boolean,
    answers: QuestionAnswer[],
    deferred: boolean,
  ) => Promise<boolean>;
}) {
  const {
    hubId,
    item,
    disabled,
    enableHotkeys,
    altKeyLabel,
    onOpenSource,
    onCollapse,
    onSubmitAnswer,
  } = props;
  const [draft, patchDraft, clearDraft] = useQuestionDraft(hubId, item.sessionId, item.requestId);
  return (
    <QuestionCard
      items={item.part.items}
      answer={item.part.answer}
      by={item.part.by}
      isChild={item.isChild}
      awaitingParent={item.part.awaitingParent}
      cancelled={item.part.cancelled}
      sourceTitle={item.sourceTitle}
      onOpenSource={onOpenSource}
      docked
      onCollapse={onCollapse}
      draft={draft}
      onDraftChange={patchDraft}
      disabled={disabled}
      enableHotkeys={enableHotkeys}
      altKeyLabel={altKeyLabel}
      onAnswer={async (answers) => {
        const ok = await onSubmitAnswer(
          item.sessionId,
          item.requestId,
          item.sourceTitle !== null,
          answers,
          Boolean(item.part.deferred),
        );
        if (ok) clearDraft();
        return ok;
      }}
    />
  );
});

export const DecisionDock = memo(function DecisionDock({ session }: { session: Session }) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const interactive = useMesh(isInteractive);
  // 仅订阅本会话待决摘要原始串，避免流式文本增量每帧触发 DecisionDock 重渲染。
  const ownPendingDigest = useMesh(
    (s) => inspectTimelineDecisions(s.timelines[session.id]).pendingDigest,
  );
  const pendingVersion = useMesh((s) => s.pendingVersion);
  // 仅序列化当前主会话直属子会话的 id/等待态/标题：复用 WeakMap 缓存索引避免每帧全扫 sessions，且 sessions 存在时以权威状态覆盖陈旧 collabs。
  const childDigest = useMesh((s) => {
    if (session.parent_id) return "";
    const list = s.collabs[session.id];
    const liveIds = sessionGroups(s.sessions).children.get(session.id);
    if ((!list || list.length === 0) && (!liveIds || liveIds.length === 0)) return "";
    const seen =
      list && list.length > 0 && liveIds && liveIds.length > 0 ? new Set<string>() : null;
    const rows: ChildDigestEntry[] = [];
    if (list) {
      for (const c of list) {
        seen?.add(c.child_id);
        const live = sessionById(s.sessions, c.child_id);
        const waiting = live
          ? !live.archived && live.status === "waiting_approval"
          : !c.archived && c.status === "waiting_approval";
        const title = live?.title || c.title || "子会话";
        rows.push({ id: c.child_id, waiting, title });
      }
    }
    if (liveIds) {
      for (const id of liveIds) {
        if (seen?.has(id)) continue;
        const x = sessionById(s.sessions, id);
        if (!x) continue;
        rows.push({
          id: x.id,
          waiting: !x.archived && x.status === "waiting_approval",
          title: x.title || "子会话",
        });
      }
    }
    return encodeChildDigest(rows);
  });

  const { childTitleMap, waitingChildIds, waitingChildIdSet } = useMemo(
    () => parseChildDigest(childDigest),
    [childDigest],
  );
  const childTitleMapRef = useRef(childTitleMap);
  childTitleMapRef.current = childTitleMap;
  const scopeRef = useRef({ hubId, sessionId: session.id });
  scopeRef.current = { hubId, sessionId: session.id };

  // 订阅已缓存子会话时间线的已解决键（WeakMap O(1) 缓存），事件到达即同步剔除。
  const resolvedChildDigest = useMesh((s) => {
    if (session.parent_id || !waitingChildIds) return "";
    const resolved: string[] = [];
    for (const cid of waitingChildIds.split(",")) {
      const ids = inspectTimelineDecisions(s.timelines[cid]).resolvedIds;
      for (const id of ids) resolved.push(`${cid}:${id}`);
    }
    return resolved.join("\n");
  });
  const resolvedChildSet = useMemo(
    () => (resolvedChildDigest ? new Set(resolvedChildDigest.split("\n")) : EMPTY_STRING_SET),
    [resolvedChildDigest],
  );

  const hasWaitingChild = waitingChildIds.length > 0;
  const [childPending, setChildPending] = useState<PendingItem[]>([]);
  // 乐观已决集合 + 在途提交锁：统一拦截本会话与子会话提交成功至事件回推间的重复提交，并阻止在途 loadPending 复活已决项。
  const [optimisticResolved, setOptimisticResolved] =
    useState<ReadonlySet<string>>(EMPTY_STRING_SET);
  const [submittingKeys, setSubmittingKeys] = useState<ReadonlySet<string>>(EMPTY_STRING_SET);
  const optimisticResolvedRef = useRef<Set<string>>(new Set());
  const submittingKeysRef = useRef<Set<string>>(new Set());
  const submitGenRef = useRef(0);
  const refreshKey = `${hubId ?? ""}|${session.id}|${pendingVersion}|${waitingChildIds}`;

  const [collapsed, setCollapsed] = useState(false);
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const seenKeysRef = useRef<Set<string>>(new Set());
  const pendingFocusReqRef = useRef<{ sessionId: string | null; requestId: string } | null>(null);

  // 切 Hub 或切主会话立即递增代次并清空待决、乐观已决、在途锁与折叠/焦点状态，防止旧请求 finally 误释放新锁。
  useEffect(() => {
    submitGenRef.current += 1;
    setChildPending([]);
    optimisticResolvedRef.current.clear();
    setOptimisticResolved(EMPTY_STRING_SET);
    submittingKeysRef.current.clear();
    setSubmittingKeys(EMPTY_STRING_SET);
    setCollapsed(false);
    setActiveKey(null);
    seenKeysRef.current.clear();
    pendingFocusReqRef.current = null;
  }, [hubId, session.id]);

  // 缓存子会话收到解决事件后，同步剔除本地 childPending 对应项。
  useEffect(() => {
    if (resolvedChildSet.size === 0) return;
    setChildPending((prev) => {
      const next = prev.filter((it) => !resolvedChildSet.has(`${it.sessionId}:${it.id}`));
      return next.length === prev.length ? prev : next;
    });
  }, [resolvedChildSet]);

  const markResolved = useCallback((sid: string, requestId: string, isChildSource: boolean) => {
    const key = `${sid}:${requestId}`;
    optimisticResolvedRef.current.add(key);
    setOptimisticResolved((prev) => {
      if (prev.has(key)) return prev;
      const next = new Set(prev);
      next.add(key);
      return next;
    });
    if (isChildSource) {
      setChildPending((prev) => {
        const next = prev.filter((it) => !(it.sessionId === sid && it.id === requestId));
        return next.length === prev.length ? prev : next;
      });
    }
  }, []);

  const submitDecision = useCallback(
    async (
      sid: string,
      requestId: string,
      isChildSource: boolean,
      action: () => Promise<boolean>,
      optimistic = true,
    ): Promise<boolean> => {
      if (!isInteractive(useMesh.getState())) return false;
      const key = `${sid}:${requestId}`;
      if (submittingKeysRef.current.has(key) || optimisticResolvedRef.current.has(key)) {
        return false;
      }
      const expected = scopeRef.current;
      const gen = submitGenRef.current;
      submittingKeysRef.current.add(key);
      setSubmittingKeys((prev) => {
        if (prev.has(key)) return prev;
        const next = new Set(prev);
        next.add(key);
        return next;
      });
      try {
        const ok = await action();
        if (
          ok &&
          optimistic &&
          submitGenRef.current === gen &&
          scopeRef.current.hubId === expected.hubId &&
          scopeRef.current.sessionId === expected.sessionId
        ) {
          markResolved(sid, requestId, isChildSource);
        }
        return ok;
      } finally {
        if (submitGenRef.current === gen) {
          submittingKeysRef.current.delete(key);
          setSubmittingKeys((prev) => {
            if (!prev.has(key)) return prev;
            const next = new Set(prev);
            next.delete(key);
            return next;
          });
        }
      }
    },
    [markResolved],
  );

  const handleSubmitAnswer = useCallback(
    (
      sid: string,
      requestId: string,
      isChildSource: boolean,
      answers: QuestionAnswer[],
      deferred: boolean,
    ) =>
      submitDecision(
        sid,
        requestId,
        isChildSource,
        () => answer(sid, requestId, answers),
        !deferred,
      ),
    [submitDecision],
  );

  // 子会话待决冒泡以服务端 list_pending 为唯一真源；静默重连宽限期内保留已挂卡片避免清空拒绝理由，重连恢复后再增量刷新。
  useEffect(() => {
    if (session.parent_id || !hasWaitingChild || !interactive) {
      setChildPending([]);
      return;
    }
    if (!connected) return;
    const expectedHubId = hubId;
    const expectedSessionId = session.id;
    const epoch = currentHubEpoch();
    let stale = false;
    const isCurrent = () =>
      !stale &&
      isHubEpoch(epoch) &&
      scopeRef.current.hubId === expectedHubId &&
      scopeRef.current.sessionId === expectedSessionId &&
      useMesh.getState().hubId === expectedHubId &&
      useMesh.getState().connection.state === "connected";
    loadPending()
      .then((list) => {
        if (!isCurrent()) return;
        const titles = childTitleMapRef.current;
        const resolved = optimisticResolvedRef.current;
        setChildPending(
          list.filter(
            (it) => titles.has(it.sessionId) && !resolved.has(`${it.sessionId}:${it.id}`),
          ),
        );
      })
      .catch((err) => {
        if (!isCurrent()) return;
        reportError(err);
      });
    return () => {
      stale = true;
    };
  }, [refreshKey, hubId, session.id, session.parent_id, hasWaitingChild, interactive, connected]);

  const items = useMemo<DockedDecisionItem[]>(() => {
    const own: DockedDecisionItem[] = [];
    if (ownPendingDigest) {
      const parts = inspectTimelineDecisions(useMesh.getState().timelines[session.id]).pendingParts;
      for (const part of parts) {
        const key = `${session.id}:${part.id}`;
        if (optimisticResolved.has(key)) continue;
        own.push({
          key,
          sessionId: session.id,
          requestId: part.id,
          isChild: Boolean(session.parent_id),
          sourceTitle: null,
          part,
          ts: part.ts,
        });
      }
    }
    const bubbled: DockedDecisionItem[] = [];
    if (!session.parent_id && hasWaitingChild) {
      for (const item of childPending) {
        if (!waitingChildIdSet.has(item.sessionId)) continue;
        const key = `${item.sessionId}:${item.id}`;
        if (resolvedChildSet.has(key) || optimisticResolved.has(key)) continue;
        const title = childTitleMap.get(item.sessionId);
        if (!title) continue;
        bubbled.push(pendingItemToDocked(item, title));
      }
    }
    return [...own, ...bubbled].sort((a, b) => a.ts - b.ts);
  }, [
    ownPendingDigest,
    session.id,
    session.parent_id,
    hasWaitingChild,
    childPending,
    waitingChildIdSet,
    resolvedChildSet,
    optimisticResolved,
    childTitleMap,
  ]);

  const itemsRef = useRef<DockedDecisionItem[]>(items);
  itemsRef.current = items;
  const baseId = useId();
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const altKeyLabel = capabilities().platform === "macos" ? "⌥" : "Alt+";
  const notificationTarget = useMesh((s) =>
    s.notificationTarget && s.notificationTarget.hubId === s.hubId ? s.notificationTarget : null,
  );

  // 锁存首张活跃卡片至 activeKey，防止更早时间戳的子会话待决项异步到达时劫持当前卡片并销毁未保存草稿。
  useLayoutEffect(() => {
    if (items.length === 0) {
      if (activeKey !== null) setActiveKey(null);
      return;
    }
    if (activeKey === null || !items.some((it) => it.key === activeKey)) {
      setActiveKey(items[0]!.key);
    }
  }, [items, activeKey]);

  // 出现新的待决请求时自动展开停靠区；短暂断连期间保留 seenKeysRef，重连回拉同项不丢失折叠态。
  useEffect(() => {
    if (!connected) return;
    let hasNew = false;
    const nextSeen = new Set<string>();
    for (const item of items) {
      nextSeen.add(item.key);
      if (!seenKeysRef.current.has(item.key)) hasNew = true;
    }
    seenKeysRef.current = nextSeen;
    if (hasNew) setCollapsed(false);
  }, [items, connected]);

  // 在父级 useChatScroll 消费 notificationTarget 之前先行锁存 { sessionId, requestId }，待待决列表就绪即展开并切到对应项。
  useLayoutEffect(() => {
    if (
      notificationTarget?.requestId &&
      (notificationTarget.sessionId === session.id ||
        (!session.parent_id &&
          notificationTarget.sessionId &&
          childTitleMap.has(notificationTarget.sessionId)))
    ) {
      pendingFocusReqRef.current = {
        sessionId: notificationTarget.sessionId,
        requestId: notificationTarget.requestId,
      };
    }
    const target = pendingFocusReqRef.current;
    if (!target) return;
    // 优先精确匹配 sessionId+requestId（防父子同 ID 误聚焦）；若通知源自当前主会话且无自身同 ID 项，允许命中冒泡子会话卡。
    const hit =
      items.find(
        (it) =>
          it.requestId === target.requestId &&
          (!target.sessionId || it.sessionId === target.sessionId),
      ) ??
      (!session.parent_id && target.sessionId === session.id
        ? items.find((it) => it.requestId === target.requestId)
        : undefined);
    if (!hit) return;
    pendingFocusReqRef.current = null;
    setCollapsed(false);
    setActiveKey(hit.key);
  }, [
    notificationTarget?.id,
    notificationTarget?.requestId,
    notificationTarget?.sessionId,
    session.id,
    session.parent_id,
    childTitleMap,
    items,
  ]);

  // 响应消息流内「已停靠在输入舱上方」占位条点击：自动展开停靠区并严格按 sessionId+requestId 切到对应请求卡。
  useEffect(() => {
    const onFocusDecision = (e: Event) => {
      const detail = (e as CustomEvent<{ sessionId?: string; requestId?: string }>).detail;
      const reqId = detail?.requestId;
      if (!reqId) return;
      const sid = detail?.sessionId ?? null;
      const hit = itemsRef.current.find(
        (it) => it.requestId === reqId && (!sid || it.sessionId === sid),
      );
      if (!hit) return;
      pendingFocusReqRef.current = null;
      setCollapsed(false);
      setActiveKey(hit.key);
    };
    window.addEventListener("mesh:focus-decision", onFocusDecision);
    return () => window.removeEventListener("mesh:focus-decision", onFocusDecision);
  }, []);

  // 点击子会话卡「去源会话」时清除旧滚动记忆并携带 requestId，直达该待决项而非落到历史滚位。
  const openSource = useCallback((item: DockedDecisionItem) => {
    const curHubId = scopeRef.current.hubId;
    forgetScrollPosition(`${curHubId ?? ""}:${item.sessionId}`);
    selectSession(item.sessionId);
    if (curHubId) {
      sourceTargetSeq = Math.max(Date.now(), sourceTargetSeq + 1);
      useMesh.setState({
        notificationTarget: {
          id: sourceTargetSeq,
          hubId: curHubId,
          sessionId: item.sessionId,
          kind: item.part.kind === "approval" ? "approval" : "question",
          requestId: item.requestId,
        },
      });
    }
  }, []);

  if (items.length === 0) return null;

  const activeIndexRaw = items.findIndex((it) => it.key === activeKey);
  const activeIdx = activeIndexRaw >= 0 ? activeIndexRaw : 0;
  const active = items[activeIdx]!;
  const panelId = `${baseId}-panel`;
  const childCount = items.filter((it) => it.sourceTitle !== null).length;
  const labelText =
    childCount > 0 && childCount < items.length
      ? `待处理 ${items.length} 项（含 ${childCount} 项子会话）`
      : childCount === items.length
        ? `子会话待处理 ${items.length} 项`
        : `待处理 ${items.length} 项`;

  const handleTabKeyDown = (e: ReactKeyboardEvent<HTMLButtonElement>, idx: number) => {
    let next: number | null = null;
    if (e.key === "ArrowRight") next = (idx + 1) % items.length;
    else if (e.key === "ArrowLeft") next = (idx - 1 + items.length) % items.length;
    else if (e.key === "Home") next = 0;
    else if (e.key === "End") next = items.length - 1;
    if (next === null) return;
    e.preventDefault();
    const target = items[next];
    if (!target) return;
    setActiveKey(target.key);
    tabRefs.current[next]?.focus({ preventScroll: true });
  };

  if (collapsed) {
    return (
      <div className={styles.dock} data-decision-dock-collapsed="">
        <button
          type="button"
          className={styles.pill}
          aria-expanded={false}
          onClick={() => setCollapsed(false)}
        >
          {active.part.kind === "approval" ? (
            <Icon name="alert" size={14} className={styles.icoWarn} />
          ) : (
            <Icon name="help" size={14} className={styles.ico} />
          )}
          <span className={styles.pillText}>{labelText}</span>
          {active.sourceTitle ? (
            <span className={styles.pillSource}>· {active.sourceTitle}</span>
          ) : null}
          <span className={styles.pillAction}>展开</span>
        </button>
      </div>
    );
  }

  return (
    <section className={styles.dock} aria-label="待处理决策" data-decision-dock="">
      {items.length > 1 ? (
        <div className={styles.switcher}>
          <span className={styles.switcherTitle}>{labelText}</span>
          <div className={styles.tabs} role="tablist" aria-label="待处理项切换">
            {items.map((item, idx) => {
              const selected = item.key === active.key;
              const title = item.sourceTitle
                ? `${item.sourceTitle} · ${item.part.kind === "approval" ? "审批" : "提问"}`
                : `${item.part.kind === "approval" ? "审批" : "提问"} ${idx + 1}`;
              return (
                <button
                  key={item.key}
                  ref={(el) => {
                    tabRefs.current[idx] = el;
                  }}
                  id={`${baseId}-tab-${idx}`}
                  type="button"
                  role="tab"
                  tabIndex={selected ? 0 : -1}
                  aria-selected={selected}
                  aria-controls={panelId}
                  className={selected ? `${styles.tab} ${styles.tabOn}` : styles.tab}
                  onClick={() => setActiveKey(item.key)}
                  onKeyDown={(e) => handleTabKeyDown(e, idx)}
                >
                  {title}
                </button>
              );
            })}
          </div>
        </div>
      ) : null}

      <div
        id={panelId}
        role={items.length > 1 ? "tabpanel" : undefined}
        aria-labelledby={items.length > 1 ? `${baseId}-tab-${activeIdx}` : undefined}
      >
        {active.part.kind === "approval" ? (
          <ApprovalCard
            key={active.key}
            tool={active.part.tool}
            command={active.part.command}
            reason={active.part.reason}
            decision={active.part.decision}
            by={active.part.by}
            isChild={active.isChild}
            cancelled={active.part.cancelled}
            disabled={!interactive || submittingKeys.has(active.key)}
            sourceTitle={active.sourceTitle}
            onOpenSource={active.sourceTitle ? () => openSource(active) : undefined}
            docked
            onCollapse={() => setCollapsed(true)}
            onDecide={(d, reason) =>
              submitDecision(active.sessionId, active.requestId, active.sourceTitle !== null, () =>
                decide(active.sessionId, active.requestId, d, reason),
              )
            }
          />
        ) : (
          <DockedQuestionItem
            key={active.key}
            hubId={hubId}
            item={active as DockedDecisionItem & { part: QuestionPart }}
            disabled={!interactive || submittingKeys.has(active.key)}
            enableHotkeys={interactive && !submittingKeys.has(active.key)}
            altKeyLabel={altKeyLabel}
            onOpenSource={active.sourceTitle ? () => openSource(active) : undefined}
            onCollapse={() => setCollapsed(true)}
            onSubmitAnswer={handleSubmitAnswer}
          />
        )}
      </div>
    </section>
  );
});
