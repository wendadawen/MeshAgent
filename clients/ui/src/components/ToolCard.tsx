// 工具调用行与分组：无框轻行 + 左侧 1.5px 导轨线 + 限高渐隐滚动组，展开为简洁终端输出。

import {
  memo,
  useCallback,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { observeElementResize, useCopyFeedback } from "./asyncHooks";
import { DiffLines } from "./DiffLines";
import { parseUnifiedDiff, type ParsedDiffLine } from "./diffParser";
import { Icon, type IconName } from "./Icon";
import styles from "./ToolCard.module.css";

const PREVIEW_CHARS = 2000;
const PREVIEW_CMD_CHARS = 2000;
const PREVIEW_DIFF_LINES = 7;
const EXPAND_STEP_CHARS = 20_000;
const COLORIZE_MAX_CHARS = 20_000;
const COLORIZE_MAX_LINES = 400;
const INLINE_DIFF_MAX_CHARS = 120_000;
const MAX_RENDER_CHARS = 200_000;
/** 通过标准 DOM 冒泡通知上层对话滚动容器释放贴底，保持 components 纯展示零跨层依赖。 */
const RELEASE_STICK_EVENT = "mesh:release-stick";
function releaseStick(target: EventTarget | null) {
  if (target instanceof HTMLElement) {
    target.dispatchEvent(new CustomEvent(RELEASE_STICK_EVENT, { bubbles: true }));
  }
}
const UNIFIED_HUNK_RE = /^@@\s+-\d+(?:,\d+)?\s+\+\d+(?:,\d+)?\s+@@/m;
const DIFF_GIT_HEADER_RE = /^diff --git /m;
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
function buildDiffPreview(diff: string, filePath: string): DiffPreviewData | null {
  const blocks = parseUnifiedDiff(diff, filePath);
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
  const head = text.trimStart().slice(0, HEAD_SUMMARY_CHARS * 4);
  const flat = head.replace(/\s+/g, " ").trim();
  if (flat.length <= HEAD_SUMMARY_CHARS && text.trimStart().length <= HEAD_SUMMARY_CHARS * 4) {
    return flat;
  }
  return `${flat.slice(0, HEAD_SUMMARY_CHARS)}…`;
}

/** 各家驱动的工具名归一为五类展示与语义图标。 */
const KINDS: { match: RegExp; label: string; prompt: string; icon: IconName }[] = [
  { match: /^(shell|execute|bash|terminal|command)$/i, label: "终端", prompt: "$", icon: "cpu" },
  { match: /^(read|view|cat|ls)$/i, label: "读取", prompt: "›", icon: "folder" },
  {
    match:
      /^(?:edit|write|edit_file|write_file|create_file|delete_file|update_file|replace_file_content|multi_replace_file_content|str_replace_editor|multiedit|notebookedit|delete|move|patch|apply_patch|file_change)$/i,
    label: "编辑",
    prompt: "±",
    icon: "compose",
  },
  { match: /^(search|grep|glob|websearch|find)$/i, label: "搜索", prompt: "⌕", icon: "search" },
  { match: /(fetch|browser|playwright|navigate)/i, label: "浏览器", prompt: "◎", icon: "globe" },
];

function kindOf(name: string) {
  const trimmed = name.trim();
  if (!trimmed) return { label: "工具", prompt: "›", icon: "info" as IconName };
  return (
    KINDS.find((k) => k.match.test(trimmed)) ?? {
      label: trimmed,
      prompt: "›",
      icon: "info" as IconName,
    }
  );
}

/** 去掉各家标题里与类别重复的英文动词、反引号与 `zsh -lc '…' / "…"` 外壳，只留命令本身。 */
function commandOf(input: string): string {
  let unwrapped = input.trim().replace(/^`([^`]*)`$/s, "$1");
  const shellMatch = /^\/bin\/(?:zsh|bash|sh) -l?c ([\s\S]+)$/.exec(unwrapped);
  if (shellMatch?.[1]) {
    unwrapped = shellMatch[1].trim();
  }
  if (unwrapped.length >= 2 && unwrapped.startsWith("'") && unwrapped.endsWith("'")) {
    unwrapped = unwrapped.slice(1, -1);
  } else if (unwrapped.length >= 2 && unwrapped.startsWith('"') && unwrapped.endsWith('"')) {
    unwrapped = unwrapped.slice(1, -1).replace(/\\"/g, '"');
  }
  const rest = unwrapped.replace(
    /^(?:Read|Edit|Write|Create|Update|Delete|Move|Find|Grep|Search|Fetch)(?:\s+File)?\s+/i,
    "",
  );
  return rest || unwrapped;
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
  onCopy?: (text: string) => Promise<boolean>;
  onToggle?: () => void;
}) {
  const [open, setOpen] = useState(false);
  const [previewDismissed, setPreviewDismissed] = useState(false);
  const [shownLimit, setShownLimit] = useState(PREVIEW_CHARS);
  const [fullCmd, setFullCmd] = useState(false);
  const { copied, copy } = useCopyFeedback(props.onCopy);
  const kind = useMemo(() => kindOf(props.name), [props.name]);
  const command = useMemo(() => commandOf(props.input), [props.input]);
  const output = props.output ?? "";
  const headSummary = useMemo(() => {
    const nl = command.indexOf("\n");
    const commandFirst = nl === -1 ? command : command.slice(0, nl);
    const raw = commandFirst || (props.ok === null ? "执行中…" : firstNonEmptyLine(output));
    return clipHeadSummary(raw);
  }, [command, output, props.ok]);
  const longCmd = command.length > PREVIEW_CMD_CHARS;
  const shownCmd = longCmd && !fullCmd ? `${command.slice(0, PREVIEW_CMD_CHARS)}…` : command;
  const capLimit = Math.min(shownLimit, MAX_RENDER_CHARS);
  const long = output.length > PREVIEW_CHARS;
  const truncated = output.length > capLimit;
  const canExpandMore = truncated && capLimit < MAX_RENDER_CHARS;
  const hitHardCap = output.length > MAX_RENDER_CHARS && capLimit >= MAX_RENDER_CHARS;
  const shown = truncated ? `${output.slice(0, capLimit)}…` : output;
  const editDiff = useMemo(
    () =>
      props.ok !== null && kind.label === "编辑" ? extractInlineDiff(kind.label, output) : null,
    [props.ok, kind.label, output],
  );
  const inlineDiff = useMemo(
    () => (open && props.ok !== null ? (editDiff ?? extractInlineDiff(kind.label, output)) : null),
    [open, props.ok, editDiff, kind.label, output],
  );
  const diffFilePath = useMemo(
    () => (editDiff || inlineDiff ? guessDiffFilePath(command) : ""),
    [editDiff, inlineDiff, command],
  );
  const diffPreview = useMemo(
    () => (editDiff ? buildDiffPreview(editDiff, diffFilePath) : null),
    [editDiff, diffFilePath],
  );
  const showDiffPreview = !open && !previewDismissed && diffPreview !== null;
  const tooLargeToColorize = shown.length > COLORIZE_MAX_CHARS;
  const renderedOut = useMemo(() => {
    if (!open || props.ok === null || inlineDiff !== null) return null;
    if (!shown) return "无输出";
    return tooLargeToColorize ? shown : colorize(shown);
  }, [open, props.ok, inlineDiff, shown, tooLargeToColorize]);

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
    <div className={open ? `${styles.tool} ${styles.open}` : styles.tool}>
      <button
        type="button"
        className={styles.head}
        aria-expanded={open}
        onClick={(e) => {
          if (!open) releaseStick(e.currentTarget);
          setOpen((v) => {
            if (v) setPreviewDismissed(true);
            return !v;
          });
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
          onClick={(e) => {
            releaseStick(e.currentTarget);
            setOpen(true);
            props.onToggle?.();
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
      {open ? (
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
                if (!fullCmd) releaseStick(e.currentTarget);
                setFullCmd((v) => !v);
              }}
            >
              {fullCmd ? "收起命令" : `展开完整命令 · ${command.length} 字`}
            </button>
          ) : null}
          {inlineDiff !== null ? (
            <div className={styles.diffWrap}>
              <DiffLines
                diff={inlineDiff}
                variant="card"
                filePath={diffFilePath}
                collapsibleFiles={false}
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
                    if (canExpandMore) releaseStick(e.currentTarget);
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

/** 同一套计数用于进行中的工具组与完成后的整轮摘要。 */
export function toolSummary(items: readonly { name: string; ok: boolean | null }[]) {
  const runningCount = items.filter((item) => item.ok === null).length;
  const failedCount = items.filter((item) => item.ok === false).length;
  const doneCount = items.length - runningCount;

  const counts = new Map<string, number>();
  for (const item of items) {
    const label = kindOf(item.name).label;
    counts.set(label, (counts.get(label) ?? 0) + 1);
  }
  const breakdown = [...counts.entries()].map(([label, n]) => `${label} ×${n}`).join(" · ");

  const title =
    runningCount > 0
      ? `执行中 · 已完成 ${doneCount}/${items.length} 项`
      : failedCount > 0
        ? `已执行 ${items.length} 项 · ${failedCount} 项失败`
        : `已执行 ${items.length} 项操作`;

  return { runningCount, failedCount, title, breakdown };
}

/** 连续多条工具调用无框聚合：左侧 1.5px 导轨线串联，展开态限高并带边缘渐隐滚动遮罩。 */
export const ToolGroup = memo(function ToolGroup(props: {
  items: ToolGroupItem[];
  totalDuration: string | null;
  live: boolean;
  onCopy?: (text: string) => Promise<boolean>;
}) {
  const { items, live, onCopy } = props;
  const [expanded, setExpanded] = useState(false);
  const scrollRef = useRef<HTMLDivElement>(null);
  const [fade, setFade] = useState<FadeState>("none");

  const { runningCount, failedCount, title, breakdown } = useMemo(
    () => toolSummary(items),
    [items],
  );
  const preview = !expanded && (runningCount > 0 || live) ? items.slice(-2) : [];
  const visible = expanded ? items : preview;

  const updateFade = useCallback(() => {
    const el = scrollRef.current;
    setFade(expanded && el ? computeFade(el) : "none");
  }, [expanded]);

  useLayoutEffect(() => {
    updateFade();
    if (!expanded) return;
    return observeElementResize(scrollRef.current, updateFade);
  }, [expanded, visible.length, updateFade]);

  const onChildToggle = useCallback(() => {
    window.requestAnimationFrame(updateFade);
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
    <div className={expanded ? `${styles.group} ${styles.open}` : styles.group}>
      <button
        type="button"
        className={styles.head}
        aria-expanded={expanded}
        onClick={(e) => {
          if (!expanded) releaseStick(e.currentTarget);
          setExpanded((v) => !v);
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
          className={expanded ? `${styles.groupBody} ${styles.groupScroll}` : styles.groupBody}
          data-fade={expanded ? fade : "none"}
          onScroll={expanded ? onScroll : undefined}
        >
          {!expanded && items.length > visible.length ? (
            <button
              type="button"
              className={styles.groupHint}
              onClick={(e) => {
                releaseStick(e.currentTarget);
                setExpanded(true);
              }}
            >
              已折叠前 {items.length - visible.length} 项，点击展开全部
            </button>
          ) : null}
          {visible.map((item) => (
            <ToolCard
              key={item.id}
              name={item.name}
              input={item.input}
              output={item.output}
              ok={item.ok}
              duration={item.duration}
              onCopy={onCopy}
              onToggle={expanded ? onChildToggle : undefined}
            />
          ))}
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
