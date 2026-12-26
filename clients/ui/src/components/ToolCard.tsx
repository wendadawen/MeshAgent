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
import { commandOf, kindOf, toolSummary } from "./toolMeta";
import styles from "./ToolCard.module.css";

const PREVIEW_CHARS = 2000;
const PREVIEW_CMD_CHARS = 2000;
const PREVIEW_DIFF_LINES = 7;
const EXPAND_STEP_CHARS = 20_000;
const COLORIZE_MAX_CHARS = 20_000;
const COLORIZE_MAX_LINES = 400;
const INLINE_DIFF_MAX_CHARS = 120_000;
const MAX_RENDER_CHARS = 200_000;
/** 通过标准 DOM 冒泡通知上层对话滚动容器释放贴底或收起回锚，保持 components 纯展示零跨层依赖。 */
const RELEASE_STICK_EVENT = "mesh:release-stick";
const ANCHOR_COLLAPSE_EVENT = "mesh:anchor-collapse";
function releaseStick(target: EventTarget | null, container?: HTMLElement | null) {
  if (target instanceof HTMLElement) {
    target.dispatchEvent(
      new CustomEvent(RELEASE_STICK_EVENT, {
        bubbles: true,
        detail: { trigger: target, container: container ?? null },
      }),
    );
  }
}
function anchorCollapse(target: EventTarget | null, container?: HTMLElement | null) {
  if (target instanceof HTMLElement) {
    target.dispatchEvent(
      new CustomEvent(ANCHOR_COLLAPSE_EVENT, {
        bubbles: true,
        detail: { trigger: target, container: container ?? null },
      }),
    );
  }
}
const UNIFIED_HUNK_RE = /^@{2,}\s+(?:-\d+(?:,\d+)?\s+)+\+\d+(?:,\d+)?\s+@{2,}/m;
const DIFF_GIT_HEADER_RE = /^diff --(?:git|cc|combined) /m;
const UNIFIED_OLD_RE = /^--- /m;
const UNIFIED_NEW_RE = /^\+\+\+ /m;

/** 识别适合直接内联渲染结构化 Diff 的工具输出（避免把超长二进制日志塞给 Diff 解析器）。 */
function extractInlineDiff(kindLabel: string, output: string): string | null {
  if (!output || output.length > INLINE_DIFF_MAX_CHARS) return null;
  if (DIFF_GIT_HEADER_RE.test(output)) return output;
  if (UNIFIED_HUNK_RE.test(output)) {
    if (kindLabel === "编辑") return output;
    if (UNIFIED_OLD_RE.test(output) && UNIFIED_NEW_RE.test(output)) return output;
  }
  return null;
}

function guessDiffFilePath(command: string): string {
  const firstLine = command.trim().split("\n")[0]?.trim() ?? "";
  if (!firstLine || firstLine.length > 240 || /[\s|;&<>`"'$()]/.test(firstLine)) return "";
  return firstLine.includes("/") || firstLine.includes(".") ? firstLine : "";
}

interface DiffPreviewData {
  added: number;
  removed: number;
  lines: ParsedDiffLine[];
  remaining: number;
}

/** 为代码修改工具提取默认展开的一小段核心 Diff（聚焦首个增删变更并保留 1 行前导上下文）。 */
function buildDiffPreview(blocks: DiffFileBlock[]): DiffPreviewData | null {
  if (blocks.length === 0) return null;
  let added = 0;
  let removed = 0;
  let totalCodeLines = 0;
  let primaryLines: ParsedDiffLine[] = [];

  for (const b of blocks) {
    added += b.added;
    removed += b.removed;
    const codeLines = b.lines.filter((l) => l.kind !== "meta" && l.kind !== "hunk");
    totalCodeLines += codeLines.length;
    if (primaryLines.length === 0 && codeLines.length > 0) primaryLines = codeLines;
  }
  if (primaryLines.length === 0) return null;

  const firstChangeIdx = primaryLines.findIndex((l) => l.kind === "add" || l.kind === "del");
  const start = firstChangeIdx > 0 ? firstChangeIdx - 1 : 0;
  const lines = primaryLines.slice(start, start + PREVIEW_DIFF_LINES);
  const remaining = Math.max(0, totalCodeLines - lines.length);
  return { added, removed, lines, remaining };
}
/** 折叠顶栏单行摘要上限：避免超长单行命令（如 base64 上传脚本）触发 macOS WebKit ellipsis 布局溢出变空白。 */
const HEAD_SUMMARY_CHARS = 240;

function clipHeadSummary(text: string): string {
  // 先裁剪前段再执行空白折叠正则，避免数百 KB 单行命令在渲染摘要时全量扫描。
  const trimmed = text.trimStart();
  const head = sliceUtf16Safe(trimmed, HEAD_SUMMARY_CHARS * 4);
  const flat = head.replace(/\s+/g, " ").trim();
  if (flat.length <= HEAD_SUMMARY_CHARS && trimmed.length <= HEAD_SUMMARY_CHARS * 4) {
    return flat;
  }
  return `${sliceUtf16Safe(flat, HEAD_SUMMARY_CHARS)}…`;
}

function firstNonEmptyLine(text: string): string {
  let start = 0;
  while (start < text.length) {
    const nl = text.indexOf("\n", start);
    const end = nl === -1 ? text.length : nl;
    const trimmed = text.slice(start, end).trim();
    if (trimmed.length > 0) return trimmed;
    if (nl === -1) break;
    start = nl + 1;
  }
  return "";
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
  onCopy?: (text: string) => Promise<boolean>;
  onToggle?: () => void;
}) {
  const [open, setOpen] = useState(false);
  const [forceCollapsed, setForceCollapsed] = useState(false);
  const [previewDismissed, setPreviewDismissed] = useState(false);
  const [shownLimit, setShownLimit] = useState(PREVIEW_CHARS);
  const [searchOutCollapsed, setSearchOutCollapsed] = useState(false);
  const [fullCmd, setFullCmd] = useState(false);
  const [searchCmdCollapsed, setSearchCmdCollapsed] = useState(false);
  const prevForceOpenRef = useRef(Boolean(props.forceOpen));
  const prevSearchHitRef = useRef(Boolean(props.searchHit));
  if (Boolean(props.forceOpen) !== prevForceOpenRef.current) {
    prevForceOpenRef.current = Boolean(props.forceOpen);
    if (forceCollapsed) setForceCollapsed(false);
  }
  if (Boolean(props.searchHit) !== prevSearchHitRef.current) {
    prevSearchHitRef.current = Boolean(props.searchHit);
    if (searchOutCollapsed) setSearchOutCollapsed(false);
    if (searchCmdCollapsed) setSearchCmdCollapsed(false);
  }
  const rootRef = useRef<HTMLDivElement>(null);
  const { copied, copy } = useCopyFeedback(props.onCopy);
  const isOpen = props.forceOpen ? !forceCollapsed : open;
  const openCard = (target: EventTarget | null) => {
    releaseStick(target, rootRef.current);
    if (props.forceOpen) setForceCollapsed(false);
    else setOpen(true);
    props.onToggle?.();
  };
  const kind = useMemo(() => kindOf(props.name, props.input), [props.name, props.input]);
  const command = useMemo(() => commandOf(props.input, kind.label), [props.input, kind.label]);
  const output = props.output ?? "";
  const headSummary = useMemo(() => {
    const nl = command.indexOf("\n");
    const commandFirst = nl === -1 ? command : command.slice(0, nl);
    const raw = commandFirst || (props.ok === null ? "执行中…" : firstNonEmptyLine(output));
    return clipHeadSummary(raw);
  }, [command, output, props.ok]);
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
  const diffPreview = useMemo(
    () => (editDiff && parsedDiffBlocks ? buildDiffPreview(parsedDiffBlocks) : null),
    [editDiff, parsedDiffBlocks],
  );
  const showDiffPreview = !isOpen && !previewDismissed && diffPreview !== null;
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
        type="button"
        className={styles.head}
        aria-expanded={isOpen}
        onClick={(e) => {
          if (isOpen) {
            anchorCollapse(e.currentTarget, rootRef.current);
            setPreviewDismissed(true);
          } else {
            releaseStick(e.currentTarget, rootRef.current);
          }
          if (props.forceOpen) setForceCollapsed((v) => !v);
          else setOpen((v) => !v);
          props.onToggle?.();
        }}
      >
        <span className={styles.icoSlot}>{status}</span>
        <span className={props.ok === false ? `${styles.kind} ${styles.err}` : styles.kind}>
          {kind.label}
        </span>
        <span className={styles.cmd}>{headSummary}</span>
        {diffPreview && (diffPreview.added > 0 || diffPreview.removed > 0) ? (
          <span className={styles.diffStats}>
            {diffPreview.added > 0 ? (
              <span className={styles.add}>+{diffPreview.added}</span>
            ) : null}
            {diffPreview.removed > 0 ? (
              <span className={styles.del}>-{diffPreview.removed}</span>
            ) : null}
          </span>
        ) : null}
        {props.duration ? <span className={styles.dur}>{props.duration}</span> : null}
        <Icon name="chevR" size={12} className={styles.chev} />
      </button>
      {showDiffPreview ? (
        <div
          className={styles.diffPreview}
          data-edit-diff-preview
          role="button"
          tabIndex={0}
          aria-label="展开完整 Diff"
          onClick={(e) => openCard(e.currentTarget)}
          onKeyDown={(e) => {
            if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              openCard(e.currentTarget);
            }
          }}
        >
          <pre className={styles.previewPre}>
            {diffPreview.lines.map((line, i) => {
              const lineNo = line.newLine ?? line.oldLine;
              const rowCls =
                line.kind === "add"
                  ? `${styles.previewLine} ${styles.previewAdd}`
                  : line.kind === "del"
                    ? `${styles.previewLine} ${styles.previewDel}`
                    : styles.previewLine;
              return (
                <div key={i} className={rowCls}>
                  <span className={styles.previewNo}>{lineNo ?? ""}</span>
                  <span className={styles.previewCode}>{line.text}</span>
                </div>
              );
            })}
          </pre>
          {diffPreview.remaining > 0 ? (
            <div className={styles.previewMore}>
              还有 {diffPreview.remaining} 行变更 · 点击展开完整 Diff
            </div>
          ) : null}
        </div>
      ) : null}
      {isOpen ? (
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
              {effectiveFullCmd ? "收起命令" : `展开完整命令 · ${command.length} 字`}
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
                      ? `展开全部 · ${output.length} 字`
                      : `继续展开 · 已显示 ${capLimit} / ${output.length} 字`
                    : hitHardCap
                      ? `收起 · 已达预览上限 ${MAX_RENDER_CHARS} / ${output.length} 字`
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
              已折叠前 {items.length - visible.length} 项，点击展开全部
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
