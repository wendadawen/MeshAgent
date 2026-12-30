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
  rafRef?: { current: number | null },
) {
  if (!(trigger instanceof HTMLElement)) return;
  if (trigger.closest("[data-docked]")) {
    // 停靠审批卡位于 .scroll 的兄弟节点内，冒泡事件到不了 .scroll；改在停靠卡自身滚动容器内露出锚点。
    if (type === ANCHOR_COLLAPSE_EVENT) {
      if (rafRef?.current != null) window.cancelAnimationFrame(rafRef.current);
      const id = window.requestAnimationFrame(() => {
        if (rafRef) rafRef.current = null;
        const target = container ?? trigger;
        if (typeof target.scrollIntoView === "function") {
          target.scrollIntoView({ block: "nearest" });
        }
      });
      if (rafRef) rafRef.current = id;
    }
    return;
  }
  trigger.dispatchEvent(
    new CustomEvent(type, {
      bubbles: true,
      detail: { trigger, container: container ?? null },
    }),
  );
}

const HEAD_MAX_CHARS = 240;
const TAIL_MAX_CHARS = 240;
const COLLAPSE_THRESHOLD = 520;
const MAX_COLLAPSED_LINES = 10;

// 匹配零宽字符、双向控制字符（含 U+061C ALM）、NBSP 及常见不可见控制符（保留 \t \n \r）。
const INVISIBLE_CHAR_RE =
  /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f\u00a0\u061c\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u2069\ufeff]/;

const INVISIBLE_CHAR_GLOBAL_RE =
  /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f\u00a0\u061c\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u2069\ufeff]/g;

const EMOJI_JOIN_CHAR_RE = /[\p{Extended_Pictographic}\u{1F3FB}-\u{1F3FF}\uFE0F]/u;

/** 判断 `\u200d` 是否位于合法 Emoji ZWJ 序列两侧，避免拆分家庭 Emoji 并误报告警。 */
function isValidEmojiZwj(text: string, index: number): boolean {
  if (text.charCodeAt(index) !== 0x200d || index <= 0 || index + 1 >= text.length) return false;
  const before = Array.from(text.slice(Math.max(0, index - 2), index)).pop() ?? "";
  const after = Array.from(text.slice(index + 1, Math.min(text.length, index + 3)))[0] ?? "";
  return EMOJI_JOIN_CHAR_RE.test(before) && EMOJI_JOIN_CHAR_RE.test(after);
}

function hasSuspiciousInvisible(text: string): boolean {
  if (!INVISIBLE_CHAR_RE.test(text)) return false;
  INVISIBLE_CHAR_GLOBAL_RE.lastIndex = 0;
  for (let m = INVISIBLE_CHAR_GLOBAL_RE.exec(text); m; m = INVISIBLE_CHAR_GLOBAL_RE.exec(text)) {
    if (!isValidEmojiZwj(text, m.index)) return true;
  }
  return false;
}

// 常见单片段高危 Shell / Git / SQL 模式（兼容续行符、长选项与常见解释器 -c）。
const SIMPLE_DANGER_RE =
  /\brm(?:\\?\s+)+-(?:[a-eg-qs-z]*[rf][a-zA-Z]*|-(?:recursive|force)\b)|\bsudo\b|\bmkfs(?:\.\w+)?\b|\bdd\s+if=|\bchmod\s+-R\s+777\b|\bgit\s+reset\s+--hard\b|\bDROP\s+(?:TABLE|DATABASE)\b|\beval\s+|\b(?:sh|bash|zsh|python3?)\s+-[a-zA-Z]*c\b/gi;

const CMD_SEG_SPLIT_RE = /[\n|;&]/;
const GIT_PUSH_RE = /\bgit\s+push\b/i;
const FORCE_FLAG_RE = /(?:--force(?:-with-lease)?|(?<=^|\s)-[a-zA-Z]*f[a-zA-Z]*)\b/i;
const FETCH_CMD_RE = /\b(?:curl|wget)\b/i;
const PIPE_SHELL_HEAD_RE = /^\s*(?:sh|bash|zsh)\b/i;

/** 线性时间查找全部高危片段区间 `[start, end)`，杜绝长命令下的 O(N²) ReDoS 回溯。 */
function findDangerRanges(text: string, stopOnFirst = false): Array<[number, number]> {
  if (!text) return [];
  const ranges: Array<[number, number]> = [];

  SIMPLE_DANGER_RE.lastIndex = 0;
  for (let m = SIMPLE_DANGER_RE.exec(text); m; m = SIMPLE_DANGER_RE.exec(text)) {
    ranges.push([m.index, m.index + m[0].length]);
    if (stopOnFirst) return ranges;
  }

  // 分段线性扫描 `git push ... --force(?:-with-lease)`，每段仅从首个 `git push` 向后检索一次。
  let segStart = 0;
  while (segStart < text.length) {
    const rest = text.slice(segStart);
    const sepMatch = CMD_SEG_SPLIT_RE.exec(rest);
    const segEnd = sepMatch ? segStart + sepMatch.index : text.length;
    const seg = text.slice(segStart, segEnd);
    const pushMatch = GIT_PUSH_RE.exec(seg);
    if (pushMatch) {
      const afterPush = pushMatch.index + pushMatch[0].length;
      const forceMatch = FORCE_FLAG_RE.exec(seg.slice(afterPush));
      if (forceMatch) {
        ranges.push([
          segStart + pushMatch.index,
          segStart + afterPush + forceMatch.index + forceMatch[0].length,
        ]);
        if (stopOnFirst) return ranges;
      }
    }
    segStart = segEnd + 1;
  }

  // 按行与管道符线性扫描相邻段 `(curl|wget) ... | (sh|bash|zsh)`。
  let lineStart = 0;
  while (lineStart < text.length) {
    const nlIdx = text.indexOf("\n", lineStart);
    const lineEnd = nlIdx >= 0 ? nlIdx : text.length;
    let prevStart = lineStart;
    let pipeIdx = text.indexOf("|", lineStart);
    while (pipeIdx >= 0 && pipeIdx < lineEnd) {
      const nextPipe = text.indexOf("|", pipeIdx + 1);
      const nextEnd = nextPipe >= 0 && nextPipe < lineEnd ? nextPipe : lineEnd;
      const nextSeg = text.slice(pipeIdx + 1, nextEnd);
      const shMatch = PIPE_SHELL_HEAD_RE.exec(nextSeg);
      if (shMatch) {
        const prevSeg = text.slice(prevStart, pipeIdx);
        const fetchMatch = FETCH_CMD_RE.exec(prevSeg);
        if (fetchMatch) {
          ranges.push([prevStart + fetchMatch.index, pipeIdx + 1 + shMatch[0].length]);
          if (stopOnFirst) return ranges;
        }
      }
      prevStart = pipeIdx + 1;
      pipeIdx = nextPipe;
    }
    lineStart = lineEnd + 1;
  }

  if (ranges.length <= 1) return ranges;
  ranges.sort((a, b) => a[0] - b[0] || a[1] - b[1]);
  const merged: Array<[number, number]> = [ranges[0]!];
  for (let i = 1; i < ranges.length; i += 1) {
    const cur = ranges[i]!;
    const last = merged[merged.length - 1]!;
    if (cur[0] <= last[1]) {
      if (cur[1] > last[1]) last[1] = cur[1];
    } else {
      merged.push(cur);
    }
  }
  return merged;
}

export function hasDangerToken(text: string): boolean {
  return findDangerRanges(text, true).length > 0;
}

function invisibleLabel(ch: string): string {
  const code = ch.charCodeAt(0);
  const hex = `U+${code.toString(16).toUpperCase().padStart(4, "0")}`;
  if (code === 0x200b) return `ZWSP ${hex}`;
  if (code === 0x200c) return `ZWNJ ${hex}`;
  if (code === 0x200d) return `ZWJ ${hex}`;
  if (code === 0xfeff) return `BOM ${hex}`;
  if (code === 0x00a0) return `NBSP ${hex}`;
  if (code === 0x2060) return `WJ ${hex}`;
  if (code === 0x061c || (code >= 0x202a && code <= 0x202e) || (code >= 0x2066 && code <= 0x2069)) {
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
    if (isValidEmojiZwj(text, m.index)) continue;
    if (m.index > last) out.push({ kind: baseKind, value: text.slice(last, m.index) });
    out.push({ kind: "invisible", value: invisibleLabel(m[0]) });
    last = m.index + m[0].length;
  }
  if (last < text.length) out.push({ kind: baseKind, value: text.slice(last) });
  return out;
}

function tokenizeCommand(text: string): Segment[] {
  if (!text) return [];
  const ranges = findDangerRanges(text);
  if (ranges.length === 0) return tokenizeInvisible(text, "text");
  const out: Segment[] = [];
  let last = 0;
  for (const [start, end] of ranges) {
    if (start > last) out.push(...tokenizeInvisible(text.slice(last, start), "text"));
    out.push(...tokenizeInvisible(text.slice(start, end), "danger"));
    last = end;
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
  const rafRef = useRef<number | null>(null);
  useEffect(() => {
    setExpanded(false);
  }, [command]);
  useEffect(
    () => () => {
      if (rafRef.current !== null) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = null;
      }
    },
    [],
  );
  const split = useMemo(() => splitHeadTailCommand(command), [command]);
  const hasInvisible = useMemo(() => hasSuspiciousInvisible(command), [command]);
  const hasDanger = useMemo(() => hasDangerToken(command), [command]);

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
                aria-label={`展开省略的 ${split.omittedChars} 字符`}
                onClick={(e) => {
                  dispatchScrollHint(RELEASE_STICK_EVENT, e.currentTarget, wrapRef.current);
                  setExpanded(true);
                }}
              >
                … 省略 {split.omittedChars} 字符 …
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
            dispatchScrollHint(ANCHOR_COLLAPSE_EVENT, e.currentTarget, wrapRef.current, rafRef);
            setExpanded(false);
          }}
        >
          收起
        </button>
      ) : null}
    </div>
  );
}
