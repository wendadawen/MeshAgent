// 工具调用行与分组：无框轻行 + 左侧 1.5px 导轨线 + 限高渐隐滚动组，展开为简洁终端输出。

import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { sliceUtf16Safe } from "../lib/format";
import { observeElementResize, useCopyFeedback } from "./asyncHooks";
import { DiffLines } from "./DiffLines";
import { parseUnifiedDiff, type DiffFileBlock, type ParsedDiffLine } from "./diffParser";
import { Icon } from "./Icon";
import {
  clipHeadSummary,
  commandOf,
  extractInlineDiff,
  firstNonEmptyLine,
  guessDiffFilePath,
  kindOf,
  toolSummary,
} from "./toolMeta";
import { describeCommand, describeMeshTool } from "./commandTitle";
import styles from "./ToolCard.module.css";

const PREVIEW_CHARS = 2000;
const PREVIEW_CMD_CHARS = 2000;
const PREVIEW_DIFF_LINES = 8;
const PREVIEW_DIFF_SLACK = 4;
const PREVIEW_DIFF_CONTEXT = 3;
const EXPAND_STEP_CHARS = 20_000;
const COLORIZE_MAX_CHARS = 20_000;
const COLORIZE_MAX_LINES = 400;
const MAX_RENDER_CHARS = 200_000;
/** 通过标准 DOM 冒泡通知上层对话滚动容器释放贴底或收起回锚，保持 components 纯展示零跨层依赖。 */
const RELEASE_STICK_EVENT = "mesh:release-stick";
const ANCHOR_COLLAPSE_EVENT = "mesh:anchor-collapse";
function dispatchHint(type: string, target: EventTarget | null, container?: HTMLElement | null) {
  if (target instanceof HTMLElement) {
    target.dispatchEvent(
      new CustomEvent(type, {
        bubbles: true,
        detail: { trigger: target, container: container ?? null },
      }),
    );
  }
}
const releaseStick = (t: EventTarget | null, c?: HTMLElement | null) =>
  dispatchHint(RELEASE_STICK_EVENT, t, c);
const anchorCollapse = (t: EventTarget | null, c?: HTMLElement | null) =>
  dispatchHint(ANCHOR_COLLAPSE_EVENT, t, c);

interface EditDiffView {
  added: number;
  removed: number;
  /** 展开态内容；单文件时去掉首个改动块之前的文件头与 `@@` 行。 */
  blocks: DiffFileBlock[];
  /** 预览态内容：展开态的开头几行，两态样式与行序一致。 */
  preview: DiffFileBlock[];
  remaining: number;
}

const isCodeLine = (l: ParsedDiffLine) => l.kind !== "meta" && l.kind !== "hunk";

/** 生成编辑卡片的展开与预览内容（不超过 12 行直接完整预览，避免为藏几行多塞展开栏）。 */
function buildEditDiffView(source: DiffFileBlock[]): EditDiffView | null {
  const blocks = source
    .map((b) => ({ ...b, lines: b.lines.slice(Math.max(0, b.lines.findIndex(isCodeLine))) }))
    .filter((b) => b.lines.some(isCodeLine));
  const first = blocks[0];
  if (!first) return null;
  const sum = (pick: (b: DiffFileBlock) => number) => blocks.reduce((n, b) => n + pick(b), 0);
  const total = sum((b) => b.lines.filter(isCodeLine).length);
  let lines = first.lines;
  if (blocks.length > 1 || total > PREVIEW_DIFF_LINES + PREVIEW_DIFF_SLACK) {
    const change = lines.findIndex((l) => l.kind === "add" || l.kind === "del");
    const start = Math.max(0, change - PREVIEW_DIFF_CONTEXT);
    lines = lines.slice(start, start + PREVIEW_DIFF_LINES);
  }
  return {
    added: sum((b) => b.added),
    removed: sum((b) => b.removed),
    blocks: source.length > 1 ? source : blocks,
    preview: [{ ...first, lines }],
    remaining: total - lines.filter(isCodeLine).length,
  };
}

export type FadeState = "none" | "top" | "bottom" | "both";

export function computeFade(el: HTMLElement): FadeState {
  const overflow = el.scrollHeight > el.clientHeight + 2;
  if (!overflow) return "none";
  const atTop = el.scrollTop <= 2;
  const atBottom = el.scrollTop + el.clientHeight >= el.scrollHeight - 2;
  if (atTop && !atBottom) return "bottom";
  if (!atTop && atBottom) return "top";
  return atTop && atBottom ? "none" : "both";
}

export const ToolCard = memo(function ToolCard(props: {
  name: string;
  input: string;
  output: string | null;
  ok: boolean | null;
  duration: string | null;
  forceOpen?: boolean;
  searchHit?: boolean;
  /** 收起时是否露出一小段改动预览（仅进行中的回合开启，结束后收成单行）。 */
  diffPreview?: boolean;
  onCopy?: (text: string) => Promise<boolean>;
  onToggle?: () => void;
}) {
  const [open, setOpen] = useState(false);
  const [forceCollapsed, setForceCollapsed] = useState(false);
  const [shownLimit, setShownLimit] = useState(PREVIEW_CHARS);
  const [searchOutCollapsed, setSearchOutCollapsed] = useState(false);
  const [fullCmd, setFullCmd] = useState(false);
  const [searchCmdCollapsed, setSearchCmdCollapsed] = useState(false);
  const [prevForceOpen, setPrevForceOpen] = useState(Boolean(props.forceOpen));
  const [prevSearchHit, setPrevSearchHit] = useState(Boolean(props.searchHit));
  if (Boolean(props.forceOpen) !== prevForceOpen) {
    setPrevForceOpen(Boolean(props.forceOpen));
    if (forceCollapsed) setForceCollapsed(false);
  }
  if (Boolean(props.searchHit) !== prevSearchHit) {
    setPrevSearchHit(Boolean(props.searchHit));
    if (searchOutCollapsed) setSearchOutCollapsed(false);
    if (searchCmdCollapsed) setSearchCmdCollapsed(false);
  }
  const rootRef = useRef<HTMLDivElement>(null);
  const headRef = useRef<HTMLButtonElement>(null);
  const { copied, copy } = useCopyFeedback(props.onCopy);
  const isOpen = props.forceOpen ? !forceCollapsed : open;
  const toggleCard = (target: EventTarget | null) => {
    if (isOpen) anchorCollapse(target, rootRef.current);
    else releaseStick(target, rootRef.current);
    if (props.forceOpen) setForceCollapsed(isOpen);
    else setOpen(!isOpen);
    props.onToggle?.();
  };
  const kind = useMemo(() => kindOf(props.name, props.input), [props.name, props.input]);
  const command = useMemo(() => commandOf(props.input, kind.label), [props.input, kind.label]);
  const output = props.output ?? "";
  const headSummary = useMemo(() => {
    const nl = command.indexOf("\n");
    const title =
      describeMeshTool(props.name, command) ??
      (kind.label === "终端"
        ? describeCommand(command)
        : nl === -1
          ? command
          : command.slice(0, nl));
    return clipHeadSummary(title || (props.ok === null ? "执行中…" : firstNonEmptyLine(output)));
  }, [props.name, kind.label, command, output, props.ok]);
  const longCmd = command.length > PREVIEW_CMD_CHARS;
  const effectiveFullCmd = props.searchHit ? !searchCmdCollapsed : fullCmd;
  const shownCmd =
    longCmd && !effectiveFullCmd ? `${sliceUtf16Safe(command, PREVIEW_CMD_CHARS)}…` : command;
  const effectiveShownLimit =
    props.searchHit && !searchOutCollapsed ? MAX_RENDER_CHARS : shownLimit;
  const capLimit = Math.min(effectiveShownLimit, MAX_RENDER_CHARS);
  const long = output.length > PREVIEW_CHARS;
  const truncated = output.length > capLimit;
  const canExpandMore = truncated && capLimit < MAX_RENDER_CHARS;
  const hitHardCap = output.length > MAX_RENDER_CHARS && capLimit >= MAX_RENDER_CHARS;
  const shown = truncated ? `${sliceUtf16Safe(output, capLimit)}…` : output;
  const editDiff = useMemo(
    () =>
      props.ok === true && kind.label === "编辑" ? extractInlineDiff(kind.label, output) : null,
    [props.ok, kind.label, output],
  );
  const inlineDiff = useMemo(
    () =>
      isOpen && props.ok !== null ? (editDiff ?? extractInlineDiff(kind.label, output)) : null,
    [isOpen, props.ok, editDiff, kind.label, output],
  );
  const diffSource = inlineDiff ?? editDiff;
  const diffFilePath = useMemo(
    () => (diffSource ? guessDiffFilePath(command) : ""),
    [diffSource, command],
  );
  const parsedDiffBlocks = useMemo(
    () => (diffSource ? parseUnifiedDiff(diffSource, diffFilePath) : null),
    [diffSource, diffFilePath],
  );
  const isMultiFileDiff = Boolean(inlineDiff && parsedDiffBlocks && parsedDiffBlocks.length > 1);
  const editView = useMemo(
    () => (editDiff && parsedDiffBlocks ? buildEditDiffView(parsedDiffBlocks) : null),
    [editDiff, parsedDiffBlocks],
  );
  const showPreview = !isOpen && Boolean(props.diffPreview);
  const tooLargeToColorize = shown.length > COLORIZE_MAX_CHARS;
  const renderedOut = useMemo(() => {
    if (!isOpen || props.ok === null || inlineDiff !== null) return null;
    if (!shown) return "无输出";
    return tooLargeToColorize ? shown : colorize(shown);
  }, [isOpen, props.ok, inlineDiff, shown, tooLargeToColorize]);

  const onCopyOut = useCallback(() => {
    const payload = output || command;
    if (payload) copy(payload);
  }, [output, command, copy]);

  const status =
    props.ok === null ? (
      <Icon name="spin" size={13} spin className={styles.run} />
    ) : props.ok ? (
      <Icon name={kind.icon} size={13} className={styles.kindIco} />
    ) : (
      <Icon name="x" size={13} className={styles.err} />
    );

  return (
    <div
      ref={rootRef}
      className={isOpen ? `${styles.tool} ${styles.open}` : styles.tool}
      data-search-part-hit={props.searchHit ? "" : undefined}
    >
      <button
        ref={headRef}
        type="button"
        className={styles.head}
        aria-expanded={isOpen}
        onClick={(e) => toggleCard(e.currentTarget)}
      >
        <span className={styles.icoSlot}>{status}</span>
        <span className={props.ok === false ? `${styles.kind} ${styles.err}` : styles.kind}>
          {kind.label}
        </span>
        <span className={isOpen && editView ? `${styles.cmd} ${styles.cmdFull}` : styles.cmd}>
          {headSummary}
        </span>
        {editView && (editView.added > 0 || editView.removed > 0) ? (
          <span className={styles.diffStats}>
            {editView.added > 0 ? <span className={styles.add}>+{editView.added}</span> : null}
            {editView.removed > 0 ? <span className={styles.del}>-{editView.removed}</span> : null}
          </span>
        ) : null}
        {props.duration ? <span className={styles.dur}>{props.duration}</span> : null}
        <Icon name="chevR" size={12} className={styles.chev} />
      </button>
      {editDiff && editView && showPreview ? (
        <div
          className={`${styles.diffPanel} ${styles.diffPreview}`}
          data-edit-diff-preview
          role="button"
          tabIndex={0}
          aria-label="展开差异"
          onClick={() => {
            if (!window.getSelection()?.toString()) toggleCard(headRef.current);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              toggleCard(headRef.current);
            }
          }}
        >
          <DiffLines
            diff={editDiff}
            parsedBlocks={editView.preview}
            filePath={diffFilePath}
            collapsibleFiles={false}
          />
          {editView.remaining > 0 ? (
            <div className={styles.diffFoot}>
              <span className={styles.diffMore}>
                <Icon name="chevD" size={11} />
                其余 {editView.remaining} 行
              </span>
            </div>
          ) : null}
        </div>
      ) : null}
      {editDiff && editView && isOpen ? (
        <div className={styles.diffPanel}>
          <div className={styles.diffWrap}>
            <DiffLines
              diff={editDiff}
              parsedBlocks={editView.blocks}
              filePath={diffFilePath}
              collapsibleFiles={isMultiFileDiff}
            />
          </div>
          <div className={styles.diffFoot}>
            <button
              type="button"
              className={styles.diffMore}
              onClick={() => toggleCard(headRef.current)}
            >
              <Icon name="chevD" size={11} className={styles.flip} />
              收起
            </button>
            <button
              type="button"
              className={copied ? `${styles.copyBtn} ${styles.ok}` : styles.copyBtn}
              title={copied ? "已复制" : "复制差异"}
              aria-label={copied ? "已复制" : "复制差异"}
              onClick={onCopyOut}
            >
              <Icon name={copied ? "check" : "copy"} size={12} />
            </button>
          </div>
        </div>
      ) : null}
      {isOpen && !editView ? (
        <div className={inlineDiff ? `${styles.term} ${styles.termDiff}` : styles.term}>
          <div className={styles.termBar}>
            <span className={styles.termTitle}>
              {command ? `${kind.prompt} ${kind.label}` : kind.label}
            </span>
            {output || command ? (
              <button
                type="button"
                className={copied ? `${styles.copyBtn} ${styles.ok}` : styles.copyBtn}
                title={copied ? "已复制" : "复制输出"}
                aria-label={copied ? "已复制" : "复制输出"}
                onClick={onCopyOut}
              >
                <Icon name={copied ? "check" : "copy"} size={12} />
              </button>
            ) : null}
          </div>
          {command ? (
            <div className={styles.line}>
              <span className={styles.prompt}>{kind.prompt}</span>
              {shownCmd}
            </div>
          ) : null}
          {longCmd ? (
            <button
              type="button"
              className={styles.more}
              onClick={(e) => {
                if (effectiveFullCmd) anchorCollapse(e.currentTarget, rootRef.current);
                else releaseStick(e.currentTarget, rootRef.current);
                if (props.searchHit) setSearchCmdCollapsed((v) => !v);
                else setFullCmd((v) => !v);
              }}
            >
              {effectiveFullCmd ? "收起" : `展开全部 (${command.length} 字)`}
            </button>
          ) : null}
          {inlineDiff !== null ? (
            <div className={styles.diffWrap}>
              <DiffLines
                diff={inlineDiff}
                parsedBlocks={parsedDiffBlocks ?? undefined}
                variant="card"
                filePath={diffFilePath}
                collapsibleFiles={isMultiFileDiff}
              />
            </div>
          ) : (
            <>
              <pre className={styles.out}>{props.ok === null ? "执行中…" : renderedOut}</pre>
              {long ? (
                <button
                  type="button"
                  className={styles.more}
                  onClick={(e) => {
                    if (canExpandMore) releaseStick(e.currentTarget, rootRef.current);
                    else anchorCollapse(e.currentTarget, rootRef.current);
                    if (props.searchHit) {
                      setSearchOutCollapsed((v) => !v);
                      return;
                    }
                    setShownLimit((cur) => {
                      if (cur >= Math.min(output.length, MAX_RENDER_CHARS)) return PREVIEW_CHARS;
                      if (output.length <= COLORIZE_MAX_CHARS) return output.length;
                      return Math.min(output.length, MAX_RENDER_CHARS, cur + EXPAND_STEP_CHARS);
                    });
                  }}
                >
                  {canExpandMore
                    ? output.length <= COLORIZE_MAX_CHARS
                      ? `展开全部 (${output.length} 字)`
                      : `更多 (${capLimit} / ${output.length} 字)`
                    : hitHardCap
                      ? `收起 (已限 ${MAX_RENDER_CHARS} / ${output.length} 字)`
                      : "收起"}
                </button>
              ) : null}
            </>
          )}
        </div>
      ) : null}
    </div>
  );
});

export interface ToolGroupItem {
  id: string;
  name: string;
  input: string;
  output: string | null;
  ok: boolean | null;
  duration: string | null;
}

/** 连续多条工具调用无框聚合：左侧 1.5px 导轨线串联，展开态限高并带边缘渐隐滚动遮罩。 */
export const ToolGroup = memo(function ToolGroup(props: {
  items: ToolGroupItem[];
  totalDuration: string | null;
  live: boolean;
  activeSearchPartId?: string | null;
  onCopy?: (text: string) => Promise<boolean>;
}) {
  const { items, live, activeSearchPartId, onCopy } = props;
  const [expanded, setExpanded] = useState(false);
  const [searchCollapsedFor, setSearchCollapsedFor] = useState<string | null>(null);
  const groupRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const fadeRafRef = useRef<number | null>(null);
  const [fade, setFade] = useState<FadeState>("none");

  const hasSearchHit = Boolean(
    activeSearchPartId && items.some((item) => item.id === activeSearchPartId),
  );
  const activeHitKey = hasSearchHit ? (activeSearchPartId ?? null) : null;
  const isExpanded = activeHitKey ? searchCollapsedFor !== activeHitKey : expanded;

  useEffect(() => {
    if (!activeHitKey) setSearchCollapsedFor(null);
  }, [activeHitKey]);

  const { runningCount, failedCount, title, breakdown } = useMemo(
    () => toolSummary(items),
    [items],
  );
  const preview = !isExpanded && (runningCount > 0 || live) ? items.slice(-2) : [];
  const visible = isExpanded ? items : preview;

  const updateFade = useCallback(() => {
    const el = scrollRef.current;
    setFade(isExpanded && el ? computeFade(el) : "none");
  }, [isExpanded]);

  useLayoutEffect(() => {
    updateFade();
    if (!isExpanded) return;
    return observeElementResize(scrollRef.current, updateFade);
  }, [isExpanded, visible.length, updateFade]);

  useEffect(() => {
    return () => {
      if (fadeRafRef.current !== null) {
        window.cancelAnimationFrame(fadeRafRef.current);
        fadeRafRef.current = null;
      }
    };
  }, []);

  const onChildToggle = useCallback(() => {
    if (fadeRafRef.current !== null) window.cancelAnimationFrame(fadeRafRef.current);
    fadeRafRef.current = window.requestAnimationFrame(() => {
      fadeRafRef.current = null;
      updateFade();
    });
  }, [updateFade]);

  const onScroll = updateFade;

  const status =
    runningCount > 0 ? (
      <Icon name="spin" size={13} spin className={styles.run} />
    ) : failedCount > 0 ? (
      <Icon name="x" size={13} className={styles.err} />
    ) : (
      <Icon name="check" size={13} className={styles.ok} />
    );

  return (
    <div ref={groupRef} className={isExpanded ? `${styles.group} ${styles.open}` : styles.group}>
      <button
        type="button"
        className={styles.head}
        aria-expanded={isExpanded}
        onClick={(e) => {
          if (isExpanded) anchorCollapse(e.currentTarget, groupRef.current);
          else releaseStick(e.currentTarget, groupRef.current);
          if (activeHitKey) {
            setSearchCollapsedFor((cur) => (cur === activeHitKey ? null : activeHitKey));
          } else {
            setExpanded((v) => !v);
          }
        }}
      >
        <span className={styles.icoSlot}>{status}</span>
        <span className={styles.groupTitle}>{title}</span>
        <span className={styles.summary}>{breakdown}</span>
        {props.totalDuration ? <span className={styles.dur}>{props.totalDuration}</span> : null}
        <Icon name="chevR" size={12} className={styles.chev} />
      </button>
      {visible.length > 0 ? (
        <div
          ref={scrollRef}
          className={
            isExpanded && !hasSearchHit
              ? `${styles.groupBody} ${styles.groupScroll}`
              : styles.groupBody
          }
          data-fade={isExpanded && !hasSearchHit ? fade : "none"}
          onScroll={isExpanded && !hasSearchHit ? onScroll : undefined}
        >
          {!isExpanded && items.length > visible.length ? (
            <button
              type="button"
              className={styles.groupHint}
              onClick={(e) => {
                releaseStick(e.currentTarget, groupRef.current);
                if (activeHitKey) setSearchCollapsedFor(null);
                else setExpanded(true);
              }}
            >
              展开前 {items.length - visible.length} 项
            </button>
          ) : null}
          {visible.map((item) => {
            const hit = Boolean(activeSearchPartId && item.id === activeSearchPartId);
            return (
              <ToolCard
                key={item.id}
                name={item.name}
                input={item.input}
                output={item.output}
                ok={item.ok}
                duration={item.duration}
                forceOpen={hit}
                searchHit={hit}
                diffPreview={live}
                onCopy={onCopy}
                onToggle={isExpanded ? onChildToggle : undefined}
              />
            );
          })}
        </div>
      ) : null}
    </div>
  );
});

/** diff 增删行与 ok / passed / FAILED / error 关键词着色（超长行/超多行回退纯文本防阻塞）。 */
function colorize(text: string): ReactNode[] | string {
  const lines = text.split("\n");
  if (lines.length > COLORIZE_MAX_LINES) return text;
  return lines.flatMap((line, i) => {
    const br = i === 0 ? [] : ["\n"];
    if (/^\+(?!\+)/.test(line))
      return [
        ...br,
        <span key={i} className={styles.add}>
          {line}
        </span>,
      ];
    if (/^-(?!-)/.test(line))
      return [
        ...br,
        <span key={i} className={styles.del}>
          {line}
        </span>,
      ];
    const parts = line.split(/\b(FAILED|error|ok|passed|Finished)\b/);
    return [
      ...br,
      ...parts.map((part, j) =>
        j % 2 === 1 ? (
          <span
            key={`${i}.${j}`}
            className={part === "FAILED" || part === "error" ? styles.del : styles.add}
          >
            {part}
          </span>
        ) : (
          part
        ),
      ),
    ];
  });
}
