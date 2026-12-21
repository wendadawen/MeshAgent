// 输入舱上方的停靠待决区：集中展示当前会话与直属子会话的待审批/待提问，支持原地批准、切题与折叠。

import {
  memo,
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { ApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import { answer, decide, selectSession } from "../../state/actions";
import { capabilities } from "../../state/connection";
import { reportError } from "../../state/errors";
import { loadPending } from "../../state/hubActions";
import { useQuestionDraft } from "../../state/questionDrafts";
import { useMesh } from "../../state/store";
import type { ApprovalPart, PendingItem, QuestionPart, Session, Timeline } from "../../state/types";
import styles from "./DecisionDock.module.css";

interface DockedDecisionItem {
  key: string;
  sessionId: string;
  requestId: string;
  isChild: boolean;
  sourceTitle: string | null;
  part: ApprovalPart | QuestionPart;
  ts: number;
}

function isPendingPart(part: ApprovalPart | QuestionPart): boolean {
  if (part.cancelled) return false;
  return part.kind === "approval" ? part.decision === null : part.answer === null;
}

function extractPendingFromTimeline(
  timeline: Timeline | undefined,
  sessionId: string,
  isChild: boolean,
  sourceTitle: string | null,
  skipAwaitingParent: boolean,
): DockedDecisionItem[] {
  if (!timeline) return [];
  const out: DockedDecisionItem[] = [];
  for (const entry of timeline.entries) {
    if (entry.kind !== "turn") continue;
    for (const part of entry.parts) {
      if (part.kind !== "approval" && part.kind !== "question") continue;
      if (!isPendingPart(part)) continue;
      if (skipAwaitingParent && part.kind === "question" && part.awaitingParent) continue;
      out.push({
        key: `${sessionId}:${part.id}`,
        sessionId,
        requestId: part.id,
        isChild,
        sourceTitle,
        part,
        ts: part.ts,
      });
    }
  }
  return out;
}

const DockedQuestionItem = memo(function DockedQuestionItem(props: {
  hubId: string | null;
  item: DockedDecisionItem & { part: QuestionPart };
  enableHotkeys: boolean;
  altKeyLabel: string;
  onOpenSource?: () => void;
  onCollapse: () => void;
  onResolved?: (sessionId: string, requestId: string) => void;
}) {
  const { hubId, item, enableHotkeys, altKeyLabel, onOpenSource, onCollapse, onResolved } = props;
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
      enableHotkeys={enableHotkeys}
      altKeyLabel={altKeyLabel}
      onAnswer={async (text) => {
        const ok = await answer(item.sessionId, item.requestId, text);
        if (ok) {
          clearDraft();
          onResolved?.(item.sessionId, item.requestId);
        }
        return ok;
      }}
    />
  );
});

function lookupCachedPart(
  sessionId: string,
  requestId: string,
): ApprovalPart | QuestionPart | null {
  const tl = useMesh.getState().timelines[sessionId];
  if (!tl) return null;
  for (let i = tl.entries.length - 1; i >= 0; i -= 1) {
    const entry = tl.entries[i];
    if (!entry || entry.kind !== "turn") continue;
    for (let j = entry.parts.length - 1; j >= 0; j -= 1) {
      const part = entry.parts[j];
      if (part && (part.kind === "approval" || part.kind === "question") && part.id === requestId) {
        return part;
      }
    }
  }
  return null;
}

function pendingItemToDocked(item: PendingItem, sourceTitle: string): DockedDecisionItem {
  const cached = lookupCachedPart(item.sessionId, item.id);
  if (item.kind === "approval") {
    return {
      key: `${item.sessionId}:${item.id}`,
      sessionId: item.sessionId,
      requestId: item.id,
      isChild: true,
      sourceTitle,
      ts: item.ts,
      part: {
        kind: "approval",
        id: item.id,
        ts: item.ts,
        tool: cached?.kind === "approval" ? cached.tool : item.tool || "操作",
        command: item.command,
        reason: item.reason,
        decision: null,
        by: "human",
        resolvedAt: null,
        cancelled: false,
      },
    };
  }
  const items =
    cached?.kind === "question" && cached.items.length > 0
      ? cached.items
      : item.items.length > 0
        ? item.items
        : [
            {
              id: item.id,
              prompt: item.prompt,
              options: item.options,
              multi_select: false,
            },
          ];
  return {
    key: `${item.sessionId}:${item.id}`,
    sessionId: item.sessionId,
    requestId: item.id,
    isChild: true,
    sourceTitle,
    ts: item.ts,
    part: {
      kind: "question",
      id: item.id,
      ts: item.ts,
      items,
      deferred: cached?.kind === "question" ? cached.deferred : item.deferred,
      answer: null,
      by: "human",
      awaitingParent: false,
      resolvedAt: null,
      cancelled: false,
    },
  };
}

export const DecisionDock = memo(function DecisionDock({ session }: { session: Session }) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const ownTimeline = useMesh((s) => s.timelines[session.id]);
  const pendingVersion = useMesh((s) => s.pendingVersion);
  // 仅序列化当前主会话直属子会话的 id/等待态/标题，避免无关会话流式更新触发重渲。
  const childDigest = useMesh((s) => {
    if (session.parent_id) return "";
    const map = new Map<string, { title: string; waiting: boolean }>();
    const list = s.collabs[session.id];
    if (list) {
      for (const c of list) {
        map.set(c.child_id, {
          title: c.title || "子会话",
          waiting: !c.archived && c.status === "waiting_approval",
        });
      }
    }
    for (const x of s.sessions) {
      if (x.parent_id !== session.id) continue;
      const existing = map.get(x.id);
      map.set(x.id, {
        title: x.title || existing?.title || "子会话",
        waiting: (!x.archived && x.status === "waiting_approval") || Boolean(existing?.waiting),
      });
    }
    if (map.size === 0) return "";
    let out = "";
    for (const [id, meta] of map) {
      if (out) out += "\n";
      out += `${id}\0${meta.waiting ? "1" : "0"}\0${meta.title}`;
    }
    return out;
  });

  const { childTitleMap, waitingChildIds, waitingChildIdSet } = useMemo(() => {
    const titleMap = new Map<string, string>();
    const waiting: string[] = [];
    if (childDigest) {
      for (const line of childDigest.split("\n")) {
        const [id, waitFlag, ...titleParts] = line.split("\0");
        if (!id) continue;
        titleMap.set(id, titleParts.join("\0") || "子会话");
        if (waitFlag === "1") waiting.push(id);
      }
    }
    return {
      childTitleMap: titleMap,
      waitingChildIds: waiting.join(","),
      waitingChildIdSet: new Set(waiting),
    };
  }, [childDigest]);
  const childTitleMapRef = useRef(childTitleMap);
  childTitleMapRef.current = childTitleMap;
  const scopeRef = useRef({ hubId, sessionId: session.id });
  scopeRef.current = { hubId, sessionId: session.id };

  // 订阅已缓存子会话时间线的已解决键：approval_resolved / question_resolved 到达即同步剔除，不等 list_pending 回包。
  const resolvedChildDigest = useMesh((s) => {
    if (session.parent_id || !waitingChildIds) return "";
    const resolved: string[] = [];
    for (const cid of waitingChildIds.split(",")) {
      const tl = s.timelines[cid];
      if (!tl) continue;
      for (const entry of tl.entries) {
        if (entry.kind !== "turn") continue;
        for (const part of entry.parts) {
          if ((part.kind === "approval" || part.kind === "question") && !isPendingPart(part)) {
            resolved.push(`${cid}:${part.id}`);
          }
        }
      }
    }
    return resolved.join("\n");
  });
  const resolvedChildSet = useMemo(
    () => new Set(resolvedChildDigest ? resolvedChildDigest.split("\n") : []),
    [resolvedChildDigest],
  );

  const hasWaitingChild = waitingChildIds.length > 0;
  const [childPending, setChildPending] = useState<PendingItem[]>([]);
  const refreshKey = `${hubId ?? ""}|${session.id}|${pendingVersion}|${waitingChildIds}`;

  // 切 Hub 或切主会话立即清空旧子会话待决缓存，防跨会话残影。
  useEffect(() => {
    setChildPending([]);
  }, [hubId, session.id]);

  // 缓存子会话收到解决事件后，同步剔除本地 childPending 对应项。
  useEffect(() => {
    if (resolvedChildSet.size === 0) return;
    setChildPending((prev) => {
      const next = prev.filter((it) => !resolvedChildSet.has(`${it.sessionId}:${it.id}`));
      return next.length === prev.length ? prev : next;
    });
  }, [resolvedChildSet]);

  const removeChildPending = useCallback((sid: string, requestId: string) => {
    setChildPending((prev) => {
      const next = prev.filter((it) => !(it.sessionId === sid && it.id === requestId));
      return next.length === prev.length ? prev : next;
    });
  }, []);

  // 子会话待决冒泡以服务端 list_pending 为唯一真源，仅随等待态与 pendingVersion 增量刷新（子会话改名不触发 RPC）。
  useEffect(() => {
    if (session.parent_id || !hasWaitingChild || !connected) {
      setChildPending([]);
      return;
    }
    const expectedHubId = hubId;
    const expectedSessionId = session.id;
    let stale = false;
    loadPending()
      .then((list) => {
        if (stale) return;
        const cur = scopeRef.current;
        if (
          cur.hubId !== expectedHubId ||
          cur.sessionId !== expectedSessionId ||
          useMesh.getState().hubId !== expectedHubId ||
          useMesh.getState().connection.state !== "connected"
        ) {
          return;
        }
        const titles = childTitleMapRef.current;
        setChildPending(list.filter((it) => titles.has(it.sessionId)));
      })
      .catch(reportError);
    return () => {
      stale = true;
    };
  }, [refreshKey, hubId, session.id, session.parent_id, hasWaitingChild, connected]);

  const items = useMemo<DockedDecisionItem[]>(() => {
    const own = extractPendingFromTimeline(
      ownTimeline,
      session.id,
      Boolean(session.parent_id),
      null,
      false,
    );
    const bubbled: DockedDecisionItem[] = [];
    if (!session.parent_id && hasWaitingChild) {
      for (const item of childPending) {
        if (!waitingChildIdSet.has(item.sessionId)) continue;
        if (resolvedChildSet.has(`${item.sessionId}:${item.id}`)) continue;
        const title = childTitleMap.get(item.sessionId);
        if (!title) continue;
        bubbled.push(pendingItemToDocked(item, title));
      }
    }
    return [...own, ...bubbled].sort((a, b) => a.ts - b.ts);
  }, [
    ownTimeline,
    session.id,
    session.parent_id,
    hasWaitingChild,
    childPending,
    waitingChildIdSet,
    resolvedChildSet,
    childTitleMap,
  ]);

  const [collapsed, setCollapsed] = useState(false);
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const seenKeysRef = useRef<Set<string>>(new Set());
  const baseId = useId();
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const altKeyLabel = capabilities().platform === "macos" ? "⌥" : "Alt+";

  // 出现新的待决请求时自动展开停靠区，避免用户错过新审批/新提问。
  useEffect(() => {
    let hasNew = false;
    const nextSeen = new Set<string>();
    for (const item of items) {
      nextSeen.add(item.key);
      if (!seenKeysRef.current.has(item.key)) hasNew = true;
    }
    seenKeysRef.current = nextSeen;
    if (hasNew) setCollapsed(false);
  }, [items]);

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
      <div className={styles.dock} data-decision-dock="collapsed">
        <button
          type="button"
          className={
            active.part.kind === "approval" ? `${styles.pill} ${styles.pillWarn}` : styles.pill
          }
          aria-expanded={false}
          onClick={() => setCollapsed(false)}
        >
          <Icon name={active.part.kind === "approval" ? "alert" : "help"} size={14} />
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
    <section className={styles.dock} aria-label="待处理决策" data-decision-dock="open">
      {items.length > 1 ? (
        <div className={styles.switcher} role="tablist" aria-label="待处理项切换">
          <span className={styles.switcherTitle}>{labelText}</span>
          <div className={styles.tabs}>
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
            sourceTitle={active.sourceTitle}
            onOpenSource={active.sourceTitle ? () => selectSession(active.sessionId) : undefined}
            docked
            onCollapse={() => setCollapsed(true)}
            onDecide={async (d, reason) => {
              const ok = await decide(active.sessionId, active.requestId, d, reason);
              if (ok && active.sourceTitle !== null) {
                removeChildPending(active.sessionId, active.requestId);
              }
              return ok;
            }}
          />
        ) : (
          <DockedQuestionItem
            key={active.key}
            hubId={hubId}
            item={active as DockedDecisionItem & { part: QuestionPart }}
            enableHotkeys
            altKeyLabel={altKeyLabel}
            onOpenSource={active.sourceTitle ? () => selectSession(active.sessionId) : undefined}
            onCollapse={() => setCollapsed(true)}
            onResolved={active.sourceTitle !== null ? removeChildPending : undefined}
          />
        )}
      </div>
    </section>
  );
});
