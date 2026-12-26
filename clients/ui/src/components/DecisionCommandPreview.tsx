// 审批命令预览：超长命令头尾双段截断、高亮不可见/控制字符与高危片段（纯展示组件）。

import { useEffect, useMemo, useRef, useState } from "react";
import { Icon } from "./Icon";
import styles from "./DecisionCommandPreview.module.css";

const RELEASE_STICK_EVENT = "mesh:release-stick";
const ANCHOR_COLLAPSE_EVENT = "mesh:anchor-collapse";

function dispatchScrollHint(
  type: typeof RELEASE_STICK_EVENT | typeof ANCHOR_COLLAPSE_EVENT,
  trigger: EventTarget | null,
  container?: HTMLElement | null,
) {
  if (trigger instanceof HTMLElement) {
    trigger.dispatchEvent(
      new CustomEvent(type, {
        bubbles: true,
        detail: { trigger, container: container ?? null },
      }),
    );
  }
}

const HEAD_MAX_CHARS = 240;
const TAIL_MAX_CHARS = 240;
const COLLAPSE_THRESHOLD = 520;
const MAX_COLLAPSED_LINES = 10;

// 匹配零宽字符、双向控制字符、NBSP 及常见不可见控制符（保留 \t \n \r）。
const INVISIBLE_CHAR_RE =
  /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f\u00a0\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u2069\ufeff]/;

const INVISIBLE_CHAR_GLOBAL_RE =
  /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f\u00a0\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u2069\ufeff]/g;

// 常见高危 Shell / Git / SQL 片段。
const DANGER_TOKEN_SOURCE = [
  String.raw`rm\s+-[a-zA-Z]*[rf][a-zA-Z]*`,
  String.raw`\bsudo\b`,
  String.raw`\bmkfs(?:\.\w+)?\b`,
  String.raw`\bdd\s+if=`,
  String.raw`chmod\s+-R\s+777`,
  String.raw`git\s+push\b[^\n|;&]*--force(?:-with-lease)?\b`,
  String.raw`git\s+reset\s+--hard\b`,
  String.raw`(?:curl|wget)\b[^|\n]*\|\s*(?:sh|bash|zsh)\b`,
  String.raw`\bDROP\s+(?:TABLE|DATABASE)\b`,
  String.raw`\beval\s+`,
].join("|");

const DANGER_CHECK_RE = new RegExp(DANGER_TOKEN_SOURCE, "i");
const DANGER_GLOBAL_RE = new RegExp(DANGER_TOKEN_SOURCE, "gi");

function invisibleLabel(ch: string): string {
  const code = ch.charCodeAt(0);
  const hex = `U+${code.toString(16).toUpperCase().padStart(4, "0")}`;
  if (code === 0x200b) return `ZWSP ${hex}`;
  if (code === 0x200c) return `ZWNJ ${hex}`;
  if (code === 0x200d) return `ZWJ ${hex}`;
  if (code === 0xfeff) return `BOM ${hex}`;
  if (code === 0x00a0) return `NBSP ${hex}`;
  if (code === 0x2060) return `WJ ${hex}`;
  if ((code >= 0x202a && code <= 0x202e) || (code >= 0x2066 && code <= 0x2069)) {
    return `BIDI ${hex}`;
  }
  return `CTRL ${hex}`;
}

/** 切分头部安全边界，避免截断 UTF-16 代理对。 */
function safeSliceStart(text: string, len: number): string {
  let end = Math.min(text.length, len);
  if (end > 0 && end < text.length) {
    const code = text.charCodeAt(end - 1);
    if (code >= 0xd800 && code <= 0xdbff) end -= 1;
  }
  return text.slice(0, end);
}

/** 切分尾部安全边界，避免截断 UTF-16 代理对。 */
function safeSliceEnd(text: string, len: number): string {
  let start = Math.max(0, text.length - len);
  if (start > 0 && start < text.length) {
    const code = text.charCodeAt(start);
    if (code >= 0xdc00 && code <= 0xdfff) start += 1;
  }
  return text.slice(start);
}

interface CommandSplit {
  truncated: boolean;
  head: string;
  tail: string;
  omittedChars: number;
}

/** 超长或多行命令执行头尾双段截断，保证开头主命令与结尾关键参数同时可见。 */
export function splitHeadTailCommand(command: string): CommandSplit {
  const lines = command.split("\n");
  const tooLong = command.length > COLLAPSE_THRESHOLD;
  const tooManyLines = lines.length > MAX_COLLAPSED_LINES;
  if (!tooLong && !tooManyLines) {
    return { truncated: false, head: command, tail: "", omittedChars: 0 };
  }
  const head = tooLong ? safeSliceStart(command, HEAD_MAX_CHARS) : lines.slice(0, 4).join("\n");
  const tail = tooLong ? safeSliceEnd(command, TAIL_MAX_CHARS) : lines.slice(-4).join("\n");
  const omittedChars = command.length - head.length - tail.length;
  if (omittedChars <= 16) {
    return { truncated: false, head: command, tail: "", omittedChars: 0 };
  }
  return { truncated: true, head, tail, omittedChars };
}

type Segment =
  | { kind: "text"; value: string }
  | { kind: "danger"; value: string }
  | { kind: "invisible"; value: string };

function tokenizeInvisible(text: string, baseKind: "text" | "danger"): Segment[] {
  if (!INVISIBLE_CHAR_RE.test(text)) {
    return text ? [{ kind: baseKind, value: text }] : [];
  }
  const out: Segment[] = [];
  INVISIBLE_CHAR_GLOBAL_RE.lastIndex = 0;
  let last = 0;
  for (let m = INVISIBLE_CHAR_GLOBAL_RE.exec(text); m; m = INVISIBLE_CHAR_GLOBAL_RE.exec(text)) {
    if (m.index > last) out.push({ kind: baseKind, value: text.slice(last, m.index) });
    out.push({ kind: "invisible", value: invisibleLabel(m[0]) });
    last = m.index + m[0].length;
  }
  if (last < text.length) out.push({ kind: baseKind, value: text.slice(last) });
  return out;
}

function tokenizeCommand(text: string): Segment[] {
  if (!text) return [];
  const out: Segment[] = [];
  DANGER_GLOBAL_RE.lastIndex = 0;
  let last = 0;
  for (let m = DANGER_GLOBAL_RE.exec(text); m; m = DANGER_GLOBAL_RE.exec(text)) {
    if (m.index > last) out.push(...tokenizeInvisible(text.slice(last, m.index), "text"));
    out.push(...tokenizeInvisible(m[0], "danger"));
    last = m.index + m[0].length;
  }
  if (last < text.length) out.push(...tokenizeInvisible(text.slice(last), "text"));
  return out;
}

function renderSegments(segments: Segment[], keyPrefix: string) {
  return segments.map((seg, idx) => {
    const key = `${keyPrefix}-${idx}`;
    if (seg.kind === "invisible") {
      return (
        <span key={key} className={styles.invisible} title="检测到不可见或控制字符">
          {seg.value}
        </span>
      );
    }
    if (seg.kind === "danger") {
      return (
        <mark key={key} className={styles.danger} title="高危命令片段">
          {seg.value}
        </mark>
      );
    }
    return seg.value;
  });
}

export function DecisionCommandPreview(props: { command: string; compact?: boolean }) {
  const { command, compact } = props;
  const [expanded, setExpanded] = useState(false);
  const wrapRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    setExpanded(false);
  }, [command]);
  const split = useMemo(() => splitHeadTailCommand(command), [command]);
  const hasInvisible = useMemo(() => INVISIBLE_CHAR_RE.test(command), [command]);
  const hasDanger = useMemo(() => DANGER_CHECK_RE.test(command), [command]);

  const showSplit = split.truncated && !expanded;
  const headSegments = useMemo(
    () => tokenizeCommand(showSplit ? split.head : command),
    [showSplit, split.head, command],
  );
  const tailSegments = useMemo(
    () => (showSplit ? tokenizeCommand(split.tail) : []),
    [showSplit, split.tail],
  );

  return (
    <div ref={wrapRef} className={styles.wrap}>
      {hasInvisible || hasDanger ? (
        <div className={styles.flags}>
          {hasDanger ? (
            <span className={`${styles.flag} ${styles.flagDanger}`}>
              <Icon name="alert" size={12} />
              含高危片段
            </span>
          ) : null}
          {hasInvisible ? (
            <span className={`${styles.flag} ${styles.flagWarn}`}>
              <Icon name="alert" size={12} />
              含不可见或控制字符
            </span>
          ) : null}
        </div>
      ) : null}
      <pre className={compact ? `${styles.cmd} ${styles.cmdCompact}` : styles.cmd}>
        <code>
          {renderSegments(headSegments, "h")}
          {showSplit ? (
            <>
              <button
                type="button"
                className={styles.ellipsis}
                aria-expanded={false}
                onClick={(e) => {
                  dispatchScrollHint(RELEASE_STICK_EVENT, e.currentTarget, wrapRef.current);
                  setExpanded(true);
                }}
              >
                … 已省略 {split.omittedChars} 个字符 · 展开全部
              </button>
              {renderSegments(tailSegments, "t")}
            </>
          ) : null}
        </code>
      </pre>
      {split.truncated && expanded ? (
        <button
          type="button"
          className={styles.collapseBtn}
          aria-expanded={true}
          onClick={(e) => {
            dispatchScrollHint(ANCHOR_COLLAPSE_EVENT, e.currentTarget, wrapRef.current);
            setExpanded(false);
          }}
        >
          收起中间片段
        </button>
      ) : null}
    </div>
  );
}
