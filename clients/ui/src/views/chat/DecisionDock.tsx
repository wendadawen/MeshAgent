// 输入舱上方的停靠待决区：集中展示当前会话与直属子会话的待审批/待提问，支持原地批准、切题与折叠。

import { memo, useEffect, useMemo, useRef, useState } from "react";
import { ApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import { answer, decide, ensureLoaded, selectSession } from "../../state/actions";
import { useQuestionDraft } from "../../state/questionDrafts";
import { useMesh } from "../../state/store";
import type { ApprovalPart, QuestionPart, Session, Timeline } from "../../state/types";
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

export const DecisionDock = memo(function DecisionDock({ session }: { session: Session }) {
  const hubId = useMesh((s) => s.hubId);
  const connected = useMesh((s) => s.connection.state === "connected");
  const timelines = useMesh((s) => s.timelines);
  const sessions = useMesh((s) => s.sessions);
  const collabs = useMesh((s) => s.collabs[session.id]);

  // 汇总当前主会话的直属子会话元数据，用于在子会话卡在等待审批时按需补拉其待决请求。
  const childTargets = useMemo(() => {
    if (session.parent_id) return [];
    const map = new Map<string, { id: string; title: string; waiting: boolean }>();
    for (const c of collabs ?? []) {
      map.set(c.child_id, {
        id: c.child_id,
        title: c.title || "子会话",
        waiting: !c.archived && c.status === "waiting_approval",
      });
    }
    for (const s of sessions) {
      if (s.parent_id !== session.id) continue;
      const existing = map.get(s.id);
      map.set(s.id, {
        id: s.id,
        title: s.title || existing?.title || "子会话",
        waiting: (!s.archived && s.status === "waiting_approval") || Boolean(existing?.waiting),
      });
    }
    return [...map.values()];
  }, [session.id, session.parent_id, collabs, sessions]);

  // 对尚未加载时间线的 waiting_approval 子会话自动触发一次加载，确保审批/提问冒泡到主会话输入舱上方。
  useEffect(() => {
    if (!connected || childTargets.length === 0) return;
    for (const child of childTargets) {
      if (child.waiting && !timelines[child.id]?.loaded) {
        void ensureLoaded(child.id);
      }
    }
  }, [connected, childTargets, timelines]);

  const items = useMemo<DockedDecisionItem[]>(() => {
    const own = extractPendingFromTimeline(
      timelines[session.id],
      session.id,
      Boolean(session.parent_id),
      null,
      false,
    );
    const bubbled: DockedDecisionItem[] = [];
    for (const child of childTargets) {
      bubbled.push(
        ...extractPendingFromTimeline(timelines[child.id], child.id, true, child.title, true),
      );
    }
    return [...own, ...bubbled].sort((a, b) => a.ts - b.ts);
  }, [timelines, session.id, session.parent_id, childTargets]);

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
