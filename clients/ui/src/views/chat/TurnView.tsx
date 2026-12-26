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
import { tick, toolDuration } from "../../lib/format";
import { handleMarkdownLink } from "../../state/linkRouter";
import { assistantReplyText } from "../../state/timelineHelpers";
import { useMesh } from "../../state/store";
import type { Part, ProviderKind, ToolPart, TurnEntry } from "../../state/types";
import { openLightbox, writeClipboard } from "../../state/ui";
import { useNow, useSmoothText } from "../hooks";
import { UserMessage } from "./UserMessage";
import { anchorChatCollapse, releaseChatStick } from "./chatScrollInput";
import { TurnChangesBar } from "./TurnChangesBar";
import { TurnFooter } from "./TurnFooter";
import dockStyles from "./DecisionDock.module.css";
import styles from "./Flow.module.css";

function focusDecision(trigger: EventTarget | null, requestId: string) {
  if (trigger instanceof HTMLElement) {
    trigger.dispatchEvent(
      new CustomEvent("mesh:focus-decision", {
        bubbles: true,
        detail: { requestId },
      }),
    );
  }
}

type RenderBlock =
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
    (part.kind === "question" && !part.cancelled && part.answer === null) ||
    (part.kind === "approval" && !part.cancelled && part.decision === null)
  );
}

export const TurnView = memo(function TurnView(props: {
  sessionId: string;
  turn: TurnEntry;
  isLast: boolean;
  activeSearchPartId?: string | null;
  isChild?: boolean;
  sessionProvider?: ProviderKind;
  active?: boolean;
}) {
  const { turn } = props;
  // 列表场景由 Flow 统一传入 isChild，避免 200+ 历史回合在每次按键/状态更新时各自扫描 sessions。
  const storeIsChild = useMesh((s) =>
    props.isChild === undefined
      ? Boolean(s.sessions.find((x) => x.id === props.sessionId)?.parent_id)
      : false,
  );
  const isChild = props.isChild ?? storeIsChild;
  const live = turn.state === "live";
  const wasLiveRef = useRef(live);
  const prevKeyRef = useRef(turn.key);
  const [expanded, setExpanded] = useState(false);
  const stepsSectionRef = useRef<HTMLDivElement>(null);
  const stepsScrollRef = useRef<HTMLDivElement>(null);
  const [stepsFade, setStepsFade] = useState<FadeState>("none");

  // 回合刚从 live 演进为 done 时保持步骤展开，避免结束瞬间自动折叠把正文甩飞；历史或重挂载仍默认折叠。
  const keyChanged = prevKeyRef.current !== turn.key;
  const justFinished = !keyChanged && wasLiveRef.current && turn.state === "done";
  const effectiveExpanded = keyChanged ? false : expanded || justFinished;

  useLayoutEffect(() => {
    if (prevKeyRef.current !== turn.key) {
      prevKeyRef.current = turn.key;
      wasLiveRef.current = live;
      setExpanded(false);
      return;
    }
    if (live) {
      wasLiveRef.current = true;
    } else if (wasLiveRef.current) {
      wasLiveRef.current = false;
      if (turn.state === "done") setExpanded(true);
    }
  }, [turn.key, live, turn.state]);

  // 只折叠已有正式答复的成功轮次，保留失败现场，不能把待处理卡片藏进过程里。
  const tail = turn.parts.at(-1);
  const answered =
    turn.state === "done" &&
    tail?.kind === "text" &&
    Boolean(assistantReplyText(tail.text, false).trim());
  const foldable =
    answered &&
    turn.parts.some((part) => part !== tail && part.kind !== "steer") &&
    !turn.parts.some(pending);
  const activeSearchPartId = props.activeSearchPartId ?? null;
  const searchInSteps = Boolean(
    foldable &&
    activeSearchPartId &&
    turn.parts.some(
      (part) => part !== tail && part.kind !== "steer" && part.id === activeSearchPartId,
    ),
  );
  const showSteps = !foldable || effectiveExpanded || searchInSteps;
  const tools = useMemo(
    () => (foldable ? turn.parts.filter((p): p is ToolPart => p.kind === "tool") : []),
    [foldable, turn.parts],
  );
  const summary = useMemo(() => (tools.length ? toolSummary(tools) : null), [tools]);
  const stepTitle = useMemo(() => {
    if (tools.length === 0) return null;
    const failed = tools.filter((t) => t.ok === false).length;
    return failed > 0 ? `${tools.length} 项操作 · ${failed} 失败` : `${tools.length} 项操作`;
  }, [tools]);
  const stepMeta = summary?.breakdown ?? "";

  const stepParts = useMemo(
    () =>
      foldable && showSteps
        ? turn.parts.filter((part) => part !== tail && part.kind !== "steer")
        : [],
    [foldable, showSteps, turn.parts, tail],
  );
  const visibleParts = useMemo(
    () =>
      foldable ? turn.parts.filter((part) => part === tail || part.kind === "steer") : turn.parts,
    [foldable, turn.parts, tail],
  );

  // 复用未变更工具组引用保住 ToolGroup memo。
  const prevBlocksRef = useRef<RenderBlock[]>([]);
  const blocks = useMemo<RenderBlock[]>(() => {
    const next: RenderBlock[] = foldable
      ? visibleParts.map((part) => ({
          kind: "part",
          part,
          isTail: part === tail,
        }))
      : groupParts(visibleParts);
    const stabilized = reuseUnchangedToolGroups(prevBlocksRef.current, next);
    prevBlocksRef.current = stabilized;
    return stabilized;
  }, [foldable, visibleParts, tail]);

  useLayoutEffect(() => {
    const el = stepsScrollRef.current;
    if (!effectiveExpanded || searchInSteps || !el) {
      setStepsFade("none");
      return;
    }
    setStepsFade(computeFade(el));
  }, [effectiveExpanded, searchInSteps, stepParts.length]);

  const onStepsScroll = useCallback(() => {
    if (stepsScrollRef.current) setStepsFade(computeFade(stepsScrollRef.current));
  }, []);

  return (
    <article className={styles.turn} data-turn-card="" data-turn-id={turn.turnId || undefined}>
      {turn.parts.length === 0 && live ? (
        <div className={styles.waiting}>
          <Icon name="spark" size={14} className={styles.thinkSpin} />
          <span className={styles.shimmer}>等待回复…</span>
        </div>
      ) : null}
      {foldable ? (
        <div ref={stepsSectionRef}>
          {!searchInSteps ? (
            <button
              type="button"
              className={styles.steps}
              aria-expanded={effectiveExpanded}
              aria-label={[effectiveExpanded ? "收起执行过程" : "查看执行过程", stepTitle]
                .filter(Boolean)
                .join(" · ")}
              onClick={(e) => {
                if (effectiveExpanded) {
                  anchorChatCollapse(e.currentTarget, stepsSectionRef.current);
                } else {
                  releaseChatStick(e.currentTarget, stepsSectionRef.current);
                }
                setExpanded(!effectiveExpanded);
              }}
            >
              <Icon name={effectiveExpanded ? "chevD" : "chevR"} size={13} />
              <span>{effectiveExpanded ? "收起执行过程" : (stepTitle ?? "查看执行过程")}</span>
              {stepMeta && !effectiveExpanded ? (
                <span className={styles.stepsMeta}>{stepMeta}</span>
              ) : null}
            </button>
          ) : null}
          {showSteps && stepParts.length > 0 ? (
            <div
              ref={stepsScrollRef}
              className={searchInSteps ? styles.stepsBodySearch : styles.stepsBody}
              data-fade={searchInSteps ? "none" : stepsFade}
              onScroll={searchInSteps ? undefined : onStepsScroll}
            >
              {stepParts.map((part) => {
                const isHit = activeSearchPartId === part.id;
                return (
                  <div
                    key={part.id}
                    className={styles.stepItem}
                    data-search-part-hit={
                      isHit && part.kind !== "tool" && part.kind !== "think" ? "" : undefined
                    }
                  >
                    <PartView
                      sessionId={props.sessionId}
                      isChild={isChild}
                      part={part}
                      live={false}
                      searchHit={isHit}
                    />
                  </div>
                );
              })}
            </div>
          ) : null}
        </div>
      ) : null}
      {blocks.map((block) =>
        block.kind === "tool_group" ? (
          <ToolGroupBlock
            key={block.key}
            parts={block.items}
            live={live && block.isTail}
            activeSearchPartId={activeSearchPartId}
          />
        ) : (
          <div
            key={block.part.id}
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
              live={live && block.isTail}
              active={props.active}
              searchHit={activeSearchPartId === block.part.id}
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
        />
      ) : null}
      <TurnFooter
        sessionId={props.sessionId}
        sessionProvider={props.sessionProvider}
        turn={turn}
        isLast={props.isLast}
        active={props.active}
      />
    </article>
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
        duration: item.durationMs === null ? null : toolDuration(item.durationMs),
      })),
    [parts],
  );
  const totalDuration = useMemo(
    () =>
      parts.some((item) => item.durationMs !== null)
        ? toolDuration(parts.reduce((sum, item) => sum + (item.durationMs ?? 0), 0))
        : null,
    [parts],
  );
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
  active?: boolean;
  searchHit?: boolean;
}) {
  const { part, sessionId, isChild } = props;
  switch (part.kind) {
    case "steer":
      return <UserMessage steer entry={part} />;
    case "think":
      return (
        <Thinking
          text={part.text}
          live={props.live}
          startTs={props.live ? part.ts : undefined}
          active={props.active}
          forceOpen={props.searchHit}
          searchHit={props.searchHit}
        />
      );
    case "text": {
      const text = assistantReplyText(part.text, props.live);
      return text ? <LiveMarkdown sessionId={sessionId} text={text} live={props.live} /> : null;
    }
    case "tool":
      return (
        <ToolCard
          name={part.name}
          input={part.input}
          output={part.output}
          ok={part.ok}
          duration={part.durationMs === null ? null : toolDuration(part.durationMs)}
          forceOpen={props.searchHit}
          searchHit={props.searchHit}
          onCopy={writeClipboard}
        />
      );
    case "approval":
      if (part.decision === null && !part.cancelled) {
        return (
          <button
            type="button"
            className={`${dockStyles.pendingAnchor} ${dockStyles.pendingAnchorWarn}`}
            onClick={(e) => focusDecision(e.currentTarget, part.id)}
          >
            <Icon name="alert" size={13} />
            <span className={dockStyles.pendingAnchorText}>
              待审批 · {part.tool}（已停靠在输入舱上方）
            </span>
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
        return (
          <button
            type="button"
            className={dockStyles.pendingAnchor}
            onClick={(e) => focusDecision(e.currentTarget, part.id)}
          >
            <Icon name="help" size={13} />
            <span className={dockStyles.pendingAnchorText}>
              待回答 · {promptPreview}（已停靠在输入舱上方）
            </span>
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

// 限制在 Markdown 增量分块阈值（320）内，实时滑窗直接走单块 light 渲染，彻底避免 60fps 重复分块与冲刷全局缓存。
const LIVE_THINK_WINDOW_CHARS = 318;

function tailWindow(text: string): string {
  if (text.length <= LIVE_THINK_WINDOW_CHARS) return text;
  let start = text.length - LIVE_THINK_WINDOW_CHARS;
  const code = text.charCodeAt(start);
  // 跳过低代理项，避免截取尾部时切碎 Emoji。
  if (code >= 0xdc00 && code <= 0xdfff) start += 1;
  return `…${text.slice(start)}`;
}

const Thinking = memo(function Thinking(props: {
  text: string;
  live: boolean;
  startTs?: number;
  active?: boolean;
  forceOpen?: boolean;
  searchHit?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const thinkRef = useRef<HTMLDivElement>(null);
  const isOpen = open || Boolean(props.forceOpen);
  const shown = useSmoothText(props.text, props.live);
  const liveTail = useMemo(() => (props.live ? tailWindow(shown) : ""), [props.live, shown]);
  const now = useNow(
    props.live && props.active !== false && props.startTs !== undefined ? 1000 : null,
  );
  const elapsed = props.live && props.startTs !== undefined ? tick(now - props.startTs) : null;

  if (props.live) {
    return (
      <div data-search-part-hit={props.searchHit ? "" : undefined}>
        <div className={styles.thinkHead}>
          <Icon name="spark" size={13} className={styles.thinkSpin} />
          <span className={styles.shimmer}>思考中</span>
          {elapsed ? <span className={styles.thinkElapsed}>· {elapsed}</span> : null}
        </div>
        {liveTail ? (
          <div className={styles.thinkLiveWrap}>
            <div className={`${styles.thinkBody} ${styles.thinkLive}`}>
              <div className={styles.thinkMd}>
                <Markdown text={liveTail} streaming onCopy={writeClipboard} />
              </div>
            </div>
          </div>
        ) : null}
      </div>
    );
  }
  return (
    <div
      ref={thinkRef}
      className={isOpen ? styles.thinkOpen : undefined}
      data-search-part-hit={props.searchHit ? "" : undefined}
    >
      <button
        type="button"
        className={styles.thinkHead}
        aria-expanded={isOpen}
        onClick={(e) => {
          if (isOpen) anchorChatCollapse(e.currentTarget, thinkRef.current);
          else releaseChatStick(e.currentTarget, thinkRef.current);
          setOpen((v) => !v);
        }}
      >
        <Icon name="chevR" size={12} className={styles.chev} />
        思考过程
      </button>
      {isOpen ? (
        <div className={styles.thinkBody}>
          <div className={styles.thinkMd}>
            <Markdown text={props.text} onCopy={writeClipboard} />
          </div>
        </div>
      ) : null}
    </div>
  );
});
