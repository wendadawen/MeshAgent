// 输入舱上方的停靠待决区：集中展示当前会话与直属子会话的待审批/待提问，支持原地批准、切题与折叠。

import { memo, useEffect, useMemo, useRef, useState } from "react";
import { ApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import { answer, decide, selectSession } from "../../state/actions";
import { reportError } from "../../state/errors";
import { loadPending } from "../../state/hubActions";
import { useQuestionDraft } from "../../state/questionDrafts";
import { useMesh } from "../../state/store";
import type { ApprovalPart, PendingItem, QuestionPart, Session, Timeline } from "../../state/types";
import styles from "./DecisionDock.module.css";

export interface DockedDecisionItem {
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
  onOpenSource?: () => void;
  onCollapse: () => void;
}) {
  const { hubId, item, enableHotkeys, onOpenSource, onCollapse } = props;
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
      onAnswer={async (text) => {
        const res = await answer(item.sessionId, item.requestId, text);
        clearDraft();
        return res;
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
        tool: cached?.kind === "approval" ? cached.tool : "操作",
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
      deferred: false,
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

  const { childTitleMap, waitingChildIds } = useMemo(() => {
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
    return { childTitleMap: titleMap, waitingChildIds: waiting.join(",") };
  }, [childDigest]);
  const hasWaitingChild = waitingChildIds.length > 0;
  const [childPending, setChildPending] = useState<PendingItem[]>([]);
  const refreshKey = `${hubId ?? ""}|${session.id}|${pendingVersion}|${waitingChildIds}`;

  // 子会话待决冒泡以服务端 list_pending 为唯一真源，随 pendingVersion 与等待态变化增量刷新。
  useEffect(() => {
    if (session.parent_id || !hasWaitingChild) {
      setChildPending([]);
      return;
    }
    if (!connected) return;
    let stale = false;
    loadPending()
      .then((list) => {
        if (!stale) setChildPending(list.filter((it) => childTitleMap.has(it.sessionId)));
      })
      .catch(reportError);
    return () => {
      stale = true;
    };
  }, [refreshKey, session.parent_id, hasWaitingChild, connected, childTitleMap]);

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
        const title = childTitleMap.get(item.sessionId);
        if (!title) continue;
        bubbled.push(pendingItemToDocked(item, title));
      }
    }
    return [...own, ...bubbled].sort((a, b) => a.ts - b.ts);
  }, [ownTimeline, session.id, session.parent_id, hasWaitingChild, childPending, childTitleMap]);

  const [collapsed, setCollapsed] = useState(false);
  const [activeKey, setActiveKey] = useState<string | null>(null);
  const seenKeysRef = useRef<Set<string>>(new Set());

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

  const active = items.find((it) => it.key === activeKey) ?? items[0]!;
  const childCount = items.filter((it) => it.sourceTitle !== null).length;
  const labelText =
    childCount > 0 && childCount < items.length
      ? `待处理 ${items.length} 项（含 ${childCount} 项子会话）`
      : childCount === items.length
        ? `子会话待处理 ${items.length} 项`
        : `待处理 ${items.length} 项`;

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
                  type="button"
                  role="tab"
                  aria-selected={selected}
                  className={selected ? `${styles.tab} ${styles.tabOn}` : styles.tab}
                  onClick={() => setActiveKey(item.key)}
                >
                  {title}
                </button>
              );
            })}
          </div>
        </div>
      ) : null}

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
          onDecide={(d) => decide(active.sessionId, active.requestId, d)}
        />
      ) : (
        <DockedQuestionItem
          key={active.key}
          hubId={hubId}
          item={active as DockedDecisionItem & { part: QuestionPart }}
          enableHotkeys
          onOpenSource={active.sourceTitle ? () => selectSession(active.sessionId) : undefined}
          onCollapse={() => setCollapsed(true)}
        />
      )}
    </section>
  );
});
