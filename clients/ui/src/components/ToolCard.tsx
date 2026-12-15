// 工具调用卡：折叠时一行（状态、类别、命令、耗时），展开为终端风格的命令与输出。

import { memo, useMemo, useState, type ReactNode } from "react";
import { Icon } from "./Icon";
import styles from "./ToolCard.module.css";

const PREVIEW_CHARS = 2000;
const PREVIEW_CMD_CHARS = 2000;
const EXPAND_STEP_CHARS = 20_000;
const COLORIZE_MAX_CHARS = 20_000;
const COLORIZE_MAX_LINES = 400;
const MAX_RENDER_CHARS = 200_000;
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

/** 各家驱动的工具名归一为五类展示。 */
const KINDS: { match: RegExp; label: string; prompt: string }[] = [
  { match: /^(shell|execute|bash|terminal|command)$/i, label: "终端", prompt: "$" },
  { match: /^(read|view|cat|ls)$/i, label: "读取", prompt: "›" },
  { match: /^(edit|write|multiedit|notebookedit|delete|move|patch)$/i, label: "编辑", prompt: "±" },
  { match: /^(search|grep|glob|websearch|find)$/i, label: "搜索", prompt: "⌕" },
  { match: /(fetch|browser|playwright|navigate)/i, label: "浏览器", prompt: "◎" },
];

function kindOf(name: string) {
  const trimmed = name.trim();
  if (!trimmed) return { label: "工具", prompt: "›" };
  return KINDS.find((k) => k.match.test(trimmed)) ?? { label: trimmed, prompt: "›" };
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
  const rest = unwrapped.replace(/^(?:Read|Edit|Write|Delete|Move|Find|Grep|Search|Fetch)\s+/, "");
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

export const ToolCard = memo(function ToolCard(props: {
  name: string;
  input: string;
  output: string | null;
  ok: boolean | null;
  duration: string | null;
}) {
  const [open, setOpen] = useState(false);
  const [shownLimit, setShownLimit] = useState(PREVIEW_CHARS);
  const [fullCmd, setFullCmd] = useState(false);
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
  const tooLargeToColorize = shown.length > COLORIZE_MAX_CHARS;
  const renderedOut = useMemo(() => {
    if (!open || props.ok === null) return null;
    if (!shown) return "无输出";
    return tooLargeToColorize ? shown : colorize(shown);
  }, [open, props.ok, shown, tooLargeToColorize]);
  const status =
    props.ok === null ? (
      <Icon name="spin" size={14} spin className={styles.run} />
    ) : props.ok ? (
      <Icon name="check" size={14} className={styles.ok} />
    ) : (
      <Icon name="x" size={14} className={styles.err} />
    );

  return (
    <div className={open ? `${styles.tool} ${styles.open}` : styles.tool}>
      <button
        type="button"
        className={styles.head}
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
      >
        {status}
        <span className={styles.kind}>{kind.label}</span>
        <span className={styles.cmd}>{headSummary}</span>
        {props.duration ? <span className={styles.dur}>{props.duration}</span> : null}
        <Icon name="chevR" size={13} className={styles.chev} />
      </button>
      {open ? (
        <div className={styles.term}>
          {command ? (
            <div className={styles.line}>
              <span className={styles.prompt}>{kind.prompt}</span>
              {shownCmd}
            </div>
          ) : null}
          {longCmd ? (
            <button type="button" className={styles.more} onClick={() => setFullCmd((v) => !v)}>
              {fullCmd ? "收起命令" : `展开完整命令 · ${command.length} 字`}
            </button>
          ) : null}
          <pre className={styles.out}>{props.ok === null ? "执行中…" : renderedOut}</pre>
          {long ? (
            <button
              type="button"
              className={styles.more}
              onClick={() =>
                setShownLimit((cur) => {
                  if (cur >= Math.min(output.length, MAX_RENDER_CHARS)) return PREVIEW_CHARS;
                  if (output.length <= COLORIZE_MAX_CHARS) return output.length;
                  return Math.min(output.length, MAX_RENDER_CHARS, cur + EXPAND_STEP_CHARS);
                })
              }
            >
              {canExpandMore
                ? output.length <= COLORIZE_MAX_CHARS
                  ? `展开全部 · ${output.length} 字`
                  : `继续展开 · 已显示 ${capLimit} / ${output.length} 字`
                : hitHardCap
                  ? `收起（已达预览上限 ${MAX_RENDER_CHARS} / ${output.length} 字）`
                  : "收起"}
            </button>
          ) : null}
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

/** 连续多条工具调用自动聚合卡片：已完成时一律默认折叠为一行摘要（含失败项不做自动展开），运行中仅显露最近两条。 */
export const ToolGroup = memo(function ToolGroup(props: {
  items: ToolGroupItem[];
  totalDuration: string | null;
  live: boolean;
}) {
  const { items, live } = props;
  const [expanded, setExpanded] = useState(false);

  const { runningCount, failedCount, title, breakdown } = useMemo(
    () => toolSummary(items),
    [items],
  );
  const preview = !expanded && (runningCount > 0 || live) ? items.slice(-2) : [];
  const visible = expanded ? items : preview;

  const status =
    runningCount > 0 ? (
      <Icon name="spin" size={14} spin className={styles.run} />
    ) : failedCount > 0 ? (
      <Icon name="x" size={14} className={styles.err} />
    ) : (
      <Icon name="check" size={14} className={styles.ok} />
    );

  return (
    <div className={expanded ? `${styles.group} ${styles.open}` : styles.group}>
      <button
        type="button"
        className={styles.head}
        aria-expanded={expanded}
        onClick={() => setExpanded((v) => !v)}
      >
        {status}
        <span className={styles.kind}>{title}</span>
        <span className={styles.summary}>{breakdown}</span>
        {props.totalDuration ? <span className={styles.dur}>{props.totalDuration}</span> : null}
        <Icon name="chevR" size={13} className={styles.chev} />
      </button>
      {visible.length > 0 ? (
        <div className={styles.groupBody}>
          {!expanded && items.length > visible.length ? (
            <button type="button" className={styles.groupHint} onClick={() => setExpanded(true)}>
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
