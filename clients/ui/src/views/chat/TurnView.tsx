// 助手回答：按发生顺序渲染思考、正文、工具、审批与提问，末尾是极简回合页脚。

import { memo, useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ApprovalCard, QuestionCard } from "../../components/DecisionCards";
import { Icon } from "../../components/Icon";
import { Markdown } from "../../components/Markdown";
import {
  ToolCard,
  ToolGroup,
  computeFade,
  type FadeState,
  type ToolGroupItem,
} from "../../components/ToolCard";
import { toolSummary } from "../../components/toolMeta";
import { tokens, toolDuration } from "../../lib/format";
import { handleMarkdownLink } from "../../state/linkRouter";
import { assistantReplyText } from "../../state/timelineHelpers";
import { useMesh } from "../../state/store";
import type { Part, ProviderKind, ToolPart, TurnEntry } from "../../state/types";
import { openLightbox, writeClipboard } from "../../state/ui";
import { useSmoothText } from "../hooks";
import { UserMessage } from "./UserMessage";
import { notifyChatToggle } from "../../components/chatToggle";
import { TurnChangesBar } from "./TurnChangesBar";
import { TurnFooter } from "./TurnFooter";
import { Thinking } from "./TurnThinking";
import dockStyles from "./DecisionDock.module.css";
import styles from "./Flow.module.css";

export const TURN_ERROR_PART_ID = "__turn_error__";

function focusDecision(trigger: EventTarget | null, sessionId: string, requestId: string) {
  if (trigger instanceof HTMLElement) {
    trigger.dispatchEvent(
      new CustomEvent("mesh:focus-decision", {
        bubbles: true,
        detail: { sessionId, requestId },
      }),
    );
  }
}

type RenderBlock =
  | { kind: "steps"; key: string; parts: Part[]; first: boolean }
  | { kind: "part"; part: Part; isTail: boolean }
  | { kind: "tool_group"; key: string; items: ToolPart[]; isTail: boolean };

/** 将相邻且数量 ≥ 2 的连续工具调用聚合成一组，保留与思考/正文/审批的精确交错顺序。 */
function groupParts(parts: Part[]): RenderBlock[] {
  const blocks: RenderBlock[] = [];
  const lastIndex = parts.length - 1;
  let i = 0;
  while (i < parts.length) {
    const current = parts[i];
    if (!current) break;
    if (current.kind !== "tool") {
      blocks.push({ kind: "part", part: current, isTail: i === lastIndex });
      i += 1;
      continue;
    }
    const batch: ToolPart[] = [current];
    let j = i + 1;
    while (j < parts.length) {
      const next = parts[j];
      if (!next || next.kind !== "tool") break;
      batch.push(next);
      j += 1;
    }
    const isTail = j - 1 === lastIndex;
    if (batch.length === 1) {
      blocks.push({ kind: "part", part: current, isTail });
    } else {
      blocks.push({ kind: "tool_group", key: `tg:${current.id}`, items: batch, isTail });
    }
    i = j;
  }
  return blocks;
}

/** 有答复后，执行过程收成一条。插话留在原位，前后各收一条。 */
function foldParts(parts: Part[]): RenderBlock[] {
  const blocks: RenderBlock[] = [];
  const last = parts.length - 1;
  let steps: Part[] = [];
  const flush = () => {
    const head = steps[0];
    if (head)
      blocks.push({
        kind: "steps",
        key: `st:${head.id}`,
        parts: steps,
        first: blocks.length === 0,
      });
    steps = [];
  };
  parts.forEach((part, i) => {
    if (i !== last && part.kind !== "steer") {
      steps.push(part);
      return;
    }
    flush();
    blocks.push({ kind: "part", part, isTail: i === last });
  });
  return blocks;
}

function reuseUnchangedToolGroups(prev: RenderBlock[], next: RenderBlock[]): RenderBlock[] {
  if (prev.length === 0) return next;
  const prevGroups = new Map<string, Extract<RenderBlock, { kind: "tool_group" }>>();
  for (const block of prev) {
    if (block.kind === "tool_group") prevGroups.set(block.key, block);
  }
  return next.map((block) => {
    if (block.kind !== "tool_group") return block;
    const old = prevGroups.get(block.key);
    if (
      old &&
      old.isTail === block.isTail &&
      old.items.length === block.items.length &&
      old.items.every((item, idx) => item === block.items[idx])
    ) {
      return old;
    }
    return block;
  });
}

function pending(part: Part) {
  return (
    (part.kind === "question" && !part.answerPending && !part.cancelled && part.answer === null) ||
    (part.kind === "approval" && !part.cancelled && part.decision === null)
  );
}

export const TurnView = memo(function TurnView(props: {
  sessionId: string;
  turn: TurnEntry;
  isLast: boolean;
  consecutive?: boolean;
  activeSearchPartId?: string | null;
  isChild?: boolean;
  sessionProvider?: ProviderKind;
  active?: boolean;
  stepsOpen?: boolean;
  onToggleSteps?: (key: string) => void;
  changesOpen?: boolean;
  onToggleChanges?: (key: string) => void;
  footerStepsOpen?: boolean;
  onToggleFooterSteps?: (key: string) => void;
}) {
  const { turn } = props;
  const scopedKey = `${props.sessionId}\0${turn.key}`;
  // 列表场景由 Flow 统一传入 isChild，避免 200+ 历史回合在每次按键/状态更新时各自扫描 sessions。
  const storeIsChild = useMesh((s) =>
    props.isChild === undefined
      ? Boolean(s.sessions.find((x) => x.id === props.sessionId)?.parent_id)
      : false,
  );
  const isChild = props.isChild ?? storeIsChild;
  const live = turn.state === "live";
  // 等待自动继续时回合未结束，但没有正在生成的内容。
  const streaming = live && !turn.resumeAt;
  const prevKeyRef = useRef(scopedKey);
  const [localExpanded, setLocalExpanded] = useState(false);
  const [openThinks, setOpenThinks] = useState<ReadonlySet<string>>(() => new Set());
  const toggleThink = useCallback((id: string) => {
    setOpenThinks((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);
  const expanded = props.onToggleSteps ? Boolean(props.stepsOpen) : localExpanded;

  // 只折叠已有正式答复的成功轮次，保留失败现场。
  const tail = turn.parts.at(-1);
  const answered =
    turn.state === "done" &&
    tail?.kind === "text" &&
    Boolean(assistantReplyText(tail.text, false).trim());
  const foldable = answered && turn.parts.length > 1 && !turn.parts.some(pending);

  useLayoutEffect(() => {
    if (prevKeyRef.current !== scopedKey) {
      prevKeyRef.current = scopedKey;
      setLocalExpanded(false);
      setOpenThinks(new Set());
    }
  }, [scopedKey]);
  const activeSearchPartId = props.activeSearchPartId ?? null;
  // 复用未变更工具组引用保住 ToolGroup memo。
  const prevBlocksRef = useRef<RenderBlock[]>([]);
  const blocks = useMemo<RenderBlock[]>(() => {
    const stabilized = reuseUnchangedToolGroups(
      prevBlocksRef.current,
      foldable ? foldParts(turn.parts) : groupParts(turn.parts),
    );
    prevBlocksRef.current = stabilized;
    return stabilized;
  }, [foldable, turn.parts]);

  const { onToggleSteps, onToggleChanges, onToggleFooterSteps } = props;
  const handleToggleSteps = useCallback(() => {
    if (onToggleSteps) onToggleSteps(turn.key);
    else setLocalExpanded((v) => !v);
  }, [onToggleSteps, turn.key]);
  const handleToggleChanges = useCallback(
    () => onToggleChanges?.(turn.key),
    [onToggleChanges, turn.key],
  );
  const handleToggleFooterSteps = useCallback(
    () => onToggleFooterSteps?.(turn.key),
    [onToggleFooterSteps, turn.key],
  );

  return (
    <article
      className={props.consecutive ? `${styles.turn} ${styles.turnContinue}` : styles.turn}
      data-turn-card=""
      data-turn-id={turn.turnId || undefined}
    >
      {turn.parts.length === 0 && streaming ? (
        <div className={styles.waiting}>
          <Icon name="spark" size={14} className={styles.thinkSpin} />
          <span className={styles.shimmer}>等待回复…</span>
        </div>
      ) : null}
      {blocks.map((block) =>
        block.kind === "steps" ? (
          <StepsFold
            key={`${scopedKey}\0${block.key}`}
            sessionId={props.sessionId}
            isChild={isChild}
            parts={block.parts}
            open={block.first ? expanded : undefined}
            onToggle={block.first ? handleToggleSteps : undefined}
            activeSearchPartId={activeSearchPartId}
            openThinks={openThinks}
            onToggleThink={toggleThink}
          />
        ) : block.kind === "tool_group" ? (
          <ToolGroupBlock
            key={`${props.sessionId}\0${block.key}`}
            parts={block.items}
            live={streaming && block.isTail}
            activeSearchPartId={activeSearchPartId}
          />
        ) : (
          <div
            key={`${props.sessionId}\0${block.part.id}`}
            data-part-id={block.part.id}
            data-needs-input={pending(block.part) || undefined}
            data-request-id={
              block.part.kind === "approval" || block.part.kind === "question"
                ? block.part.id
                : undefined
            }
            data-search-part-hit={
              activeSearchPartId === block.part.id &&
              block.part.kind !== "tool" &&
              block.part.kind !== "think"
                ? ""
                : undefined
            }
            data-reply-start={(props.isLast && answered && block.isTail) || undefined}
            data-turn-reply-start={(answered && block.isTail) || undefined}
          >
            <PartView
              sessionId={props.sessionId}
              isChild={isChild}
              part={block.part}
              live={streaming && block.isTail}
              diffPreview={live}
              active={props.active}
              searchHit={activeSearchPartId === block.part.id}
              thinkOpen={openThinks.has(block.part.id)}
              onToggleThink={toggleThink}
            />
          </div>
        ),
      )}
      {!live ? (
        <TurnChangesBar
          sessionId={props.sessionId}
          parts={turn.parts}
          gitBaseSha={turn.gitBaseSha}
          gitHeadSha={turn.gitHeadSha}
          open={props.changesOpen}
          onToggle={onToggleChanges ? handleToggleChanges : undefined}
        />
      ) : null}
      <TurnFooter
        sessionId={props.sessionId}
        sessionProvider={props.sessionProvider}
        turn={turn}
        isLast={props.isLast}
        active={props.active}
        stepsOpen={props.footerStepsOpen}
        onToggleSteps={onToggleFooterSteps ? handleToggleFooterSteps : undefined}
        searchErrorHit={activeSearchPartId === TURN_ERROR_PART_ID}
      />
    </article>
  );
});

const StepsFold = memo(function StepsFold(props: {
  sessionId: string;
  isChild: boolean;
  parts: Part[];
  open?: boolean;
  onToggle?: () => void;
  activeSearchPartId: string | null;
  openThinks: ReadonlySet<string>;
  onToggleThink: (id: string) => void;
}) {
  const { parts, activeSearchPartId, onToggle } = props;
  const [localOpen, setLocalOpen] = useState(false);
  const open = onToggle ? Boolean(props.open) : localOpen;
  const sectionRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const [fade, setFade] = useState<FadeState>("none");
  const searching = Boolean(activeSearchPartId && parts.some((p) => p.id === activeSearchPartId));
  const { title, meta } = useMemo(() => {
    const tools = parts.filter((p): p is ToolPart => p.kind === "tool");
    if (tools.length === 0) {
      const thinks = parts.flatMap((p) => (p.kind === "think" ? [p.text.trim().length] : []));
      const chars = thinks.length === parts.length ? thinks.reduce((a, b) => a + b, 0) : 0;
      return { title: chars > 0 ? `思考 · ${tokens(chars)} 字` : null, meta: "" };
    }
    const { failedCount, breakdown } = toolSummary(tools);
    const count = `${tools.length} 项操作`;
    return { title: failedCount > 0 ? `${count} · ${failedCount} 失败` : count, meta: breakdown };
  }, [parts]);
  const updateFade = useCallback(() => {
    if (scrollRef.current) setFade(computeFade(scrollRef.current));
  }, []);
  useLayoutEffect(() => {
    if (open && !searching) updateFade();
  }, [open, searching, parts.length, updateFade]);

  return (
    <div ref={sectionRef}>
      {!searching ? (
        <button
          type="button"
          className={styles.steps}
          aria-expanded={open}
          aria-label={[open ? "收起执行过程" : "查看执行过程", title].filter(Boolean).join(" · ")}
          onClick={(e) => {
            notifyChatToggle(e.currentTarget, sectionRef.current);
            if (onToggle) onToggle();
            else setLocalOpen((v) => !v);
          }}
        >
          <Icon name={open ? "chevD" : "chevR"} size={13} />
          <span>{open ? "收起执行过程" : (title ?? "查看执行过程")}</span>
          {meta && !open ? <span className={styles.stepsMeta}>{meta}</span> : null}
        </button>
      ) : null}
      {open || searching ? (
        <div
          ref={scrollRef}
          className={searching ? styles.stepsBodySearch : styles.stepsBody}
          data-fade={searching ? "none" : fade}
          onScroll={searching ? undefined : updateFade}
        >
          {parts.map((part) => {
            const isHit = activeSearchPartId === part.id;
            return (
              <div
                key={part.id}
                data-part-id={part.id}
                className={styles.stepItem}
                data-search-part-hit={
                  isHit && part.kind !== "tool" && part.kind !== "think" ? "" : undefined
                }
              >
                <PartView
                  sessionId={props.sessionId}
                  isChild={props.isChild}
                  part={part}
                  live={false}
                  searchHit={isHit}
                  thinkOpen={props.openThinks.has(part.id)}
                  onToggleThink={props.onToggleThink}
                />
              </div>
            );
          })}
        </div>
      ) : null}
    </div>
  );
});

const ToolGroupBlock = memo(function ToolGroupBlock(props: {
  parts: readonly ToolPart[];
  live: boolean;
  activeSearchPartId?: string | null;
}) {
  const { parts, live } = props;
  const items = useMemo<ToolGroupItem[]>(
    () =>
      parts.map((item) => ({
        id: item.id,
        name: item.name,
        input: item.input,
        output: item.output,
        ok: item.ok,
        duration:
          item.durationMs !== null && Number.isFinite(item.durationMs) && item.durationMs >= 0
            ? toolDuration(item.durationMs)
            : null,
      })),
    [parts],
  );
  const totalDuration = useMemo(() => {
    let total = 0;
    let count = 0;
    for (const item of parts) {
      if (item.durationMs !== null && Number.isFinite(item.durationMs) && item.durationMs >= 0) {
        total += item.durationMs;
        count += 1;
      }
    }
    return count > 0 ? toolDuration(total) : null;
  }, [parts]);
  return (
    <ToolGroup
      items={items}
      totalDuration={totalDuration}
      live={live}
      activeSearchPartId={props.activeSearchPartId}
      onCopy={writeClipboard}
    />
  );
});

/** 已结案决策卡不会渲染交互按钮，避免为不可达分支反复创建闭包或依赖写操作。 */

const PartView = memo(function PartView(props: {
  sessionId: string;
  isChild: boolean;
  part: Part;
  live: boolean;
  diffPreview?: boolean;
  active?: boolean;
  searchHit?: boolean;
  thinkOpen?: boolean;
  onToggleThink?: (id: string) => void;
}) {
  const { part, sessionId, isChild } = props;
  switch (part.kind) {
    case "steer":
      return (
        <UserMessage
          sessionId={sessionId}
          steer
          unseen={part.unseen}
          entry={part}
          searching={props.searchHit}
        />
      );
    case "think":
      return (
        <Thinking
          partId={part.id}
          text={part.text}
          live={props.live}
          startTs={props.live ? part.ts : undefined}
          active={props.active}
          forceOpen={props.searchHit}
          searchHit={props.searchHit}
          controlledOpen={props.thinkOpen}
          onToggleOpen={props.onToggleThink}
        />
      );
    case "text": {
      const text = assistantReplyText(part.text, props.live);
      return text ? <LiveMarkdown sessionId={sessionId} text={text} live={props.live} /> : null;
    }
    case "tool":
      return (
        <ToolCard
          key={`${sessionId}\0${part.id}`}
          name={part.name}
          input={part.input}
          output={part.output}
          ok={part.ok}
          duration={
            part.durationMs !== null && Number.isFinite(part.durationMs) && part.durationMs >= 0
              ? toolDuration(part.durationMs)
              : null
          }
          forceOpen={props.searchHit}
          searchHit={props.searchHit}
          diffPreview={props.diffPreview}
          onCopy={writeClipboard}
        />
      );
    case "approval":
      if (part.decision === null && !part.cancelled) {
        return (
          <button
            type="button"
            className={dockStyles.pendingAnchor}
            onClick={(e) => focusDecision(e.currentTarget, sessionId, part.id)}
          >
            <Icon name="alert" size={13} className={dockStyles.icoWarn} />
            <span className={dockStyles.pendingAnchorText}>待审批 · {part.tool}</span>
          </button>
        );
      }
      return (
        <ApprovalCard
          tool={part.tool}
          command={part.command}
          reason={part.reason}
          decision={part.decision}
          by={part.by}
          isChild={isChild}
          cancelled={part.cancelled}
        />
      );
    case "question":
      if (part.answer === null && !part.cancelled) {
        const promptPreview = part.items[0]?.prompt.trim() || "待回答问题";
        if (part.answerPending)
          return <span className={dockStyles.pendingAnchorText}>回答待发送 · {promptPreview}</span>;
        return (
          <button
            type="button"
            className={dockStyles.pendingAnchor}
            onClick={(e) => focusDecision(e.currentTarget, sessionId, part.id)}
          >
            <Icon name="help" size={13} className={dockStyles.ico} />
            <span className={dockStyles.pendingAnchorText}>待回答 · {promptPreview}</span>
          </button>
        );
      }
      return (
        <QuestionCard
          items={part.items}
          answer={part.answer}
          by={part.by}
          isChild={isChild}
          awaitingParent={part.awaitingParent}
          cancelled={part.cancelled}
        />
      );
  }
});

const LiveMarkdown = memo(function LiveMarkdown(props: {
  sessionId: string;
  text: string;
  live: boolean;
}) {
  const shown = useSmoothText(props.text, props.live);
  const openLink = useCallback(
    (url: string) => handleMarkdownLink(props.sessionId, url),
    [props.sessionId],
  );
  return (
    <Markdown
      text={shown}
      streaming={props.live}
      onOpenLink={openLink}
      onPreviewImage={openLightbox}
      onCopy={writeClipboard}
    />
  );
});
