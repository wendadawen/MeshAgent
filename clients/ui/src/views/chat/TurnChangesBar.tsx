// 回合变更文件汇总卡片：完整提取 Claude / Codex / Antigravity 本轮编辑的全部文件与增删统计，点击直达工作区 Diff 审阅页。

import { memo, useEffect, useMemo, useRef, useState } from "react";
import { parseUnifiedDiff, type DiffFileBlock } from "../../components/diffParser";
import { Icon } from "../../components/Icon";
import {
  isAbsoluteFilePath,
  normalizeRelativePath,
  resolveRelativeFromDir,
} from "../../state/linkRouter";
import { sessionById } from "../../state/sessionIndex";
import { useMesh } from "../../state/store";
import type { Part } from "../../state/types";
import { openWorkspaceFile } from "../../state/ui";
import { anchorChatCollapse, releaseChatStick } from "./chatScrollInput";
import styles from "./TurnChangesBar.module.css";

const EDIT_TOOL_RE =
  /^(?:edit|write|edit_file|write_file|write_to_file|create_file|delete_file|update_file|replace_file_content|multi_replace_file_content|str_replace_editor|multiedit|notebookedit|delete|move|patch|apply_patch|file_change|filechange)$/i;
const DIFF_HUNK_RE = /^@@\s+-\d+(?:,\d+)?\s+\+\d+(?:,\d+)?\s+@@/m;
const DIFF_GIT_RE = /^diff --git /m;
const INPUT_VERB_RE =
  /^(?:Edit|Edited|Editing|Write|Wrote|Writing|Create|Created|Creating|Update|Updated|Modify|Modified|MultiEdit|NotebookEdit|Delete|Deleted|Move|Moved|Patch|Patched|编辑|写入|新建|创建|修改|删除)\s+/i;
const APPLY_PATCH_FILE_RE = /^\*\*\*\s+(?:Update|Add|Delete)\s+File:\s+(.+)$/gm;
const EDIT_STATS_PAIR_RE = /\(\+(\d+)\/-(\d+)/g;
const STATS_PREFIX_GLOBAL_RE = /\b(?:in|to|file)\s+/gi;
const OUTPUT_PATH_RE =
  /(?:Made\s+\d+\s+replacement\w*\s+in|Applied\s+\d+\s+edits?(?:(?:\s*\([^)\r\n]{0,80}\)|\s+[^\s/\r\n()]{1,40})?\s+(?:in|to)|:(?:\s+(?:in|to))?)|Created\s+file|Wrote(?:\s+\d+\s+lines?)?\s+to|Updated\s+file|Edited)\s+(?:`([^`'";\r\n]+)`|([^\s`'";]+))/i;
const KNOWN_EXTENSIONLESS_FILES = new Set([
  "dockerfile",
  "makefile",
  "procfile",
  "justfile",
  "vagrantfile",
  "gemfile",
  "rakefile",
  "brewfile",
  "license",
  "readme",
  "changelog",
  "notice",
  "authors",
  "codeowners",
  "owners",
  "jenkinsfile",
  "caddyfile",
  "taskfile",
  "tiltfile",
  "configure",
]);
const LINE_NOTE_RE = /\s+(?:starting at line|at line|lines?|第\s*\d+).*$/i;
const OUTPUT_PROSE_PREFIX_RE =
  /^(?:Made\s+\d+|Applied\s+\d+|Created\s+file|Wrote(?:\s+\d+\s+lines?)?\s+to|Updated(?:\s+file)?|Edited|Modified|Deleted|Saved)\s+/i;
const FILE_EXT_RE = /\.[a-zA-Z0-9_-]{1,12}$/;
const SENTENCE_END_RE = /[!?]$/;
const BAD_PATH_CHAR_RE = /[|;&<>`"'*?]/;
const BIDI_DISPLAY_RE = /[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g;
const MAX_STAT_COUNT = 999_999_999;

const safeDisplayText = (s: string): string => s.replace(BIDI_DISPLAY_RE, "");

function parseLineStat(raw: string | undefined): number {
  if (!raw) return 0;
  if (raw.length > 9) return MAX_STAT_COUNT;
  const n = Number.parseInt(raw, 10);
  if (!Number.isFinite(n) || n <= 0) return 0;
  return Math.min(n, MAX_STAT_COUNT);
}

function formatLineCount(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0";
  if (n >= MAX_STAT_COUNT) return "999M+";
  if (n >= 1_000_000) return `${Math.round(n / 100_000) / 10}M`;
  return String(Math.floor(n));
}

/** 代理对安全截断，避免在 UTF-16 高低代理之间劈裂字符。 */
function safeSlice(text: string, limit: number): string {
  if (text.length <= limit) return text;
  let end = limit;
  const prev = text.charCodeAt(end - 1);
  if (prev >= 0xd800 && prev <= 0xdbff) end -= 1;
  return text.slice(0, end);
}

function safeSliceFromEnd(text: string, limit: number): string {
  if (text.length <= limit) return text;
  let start = text.length - limit;
  const code = text.charCodeAt(start);
  if (code >= 0xdc00 && code <= 0xdfff) start += 1;
  return text.slice(start);
}

function isKnownExtensionless(name: string): boolean {
  const base = name.slice(name.lastIndexOf("/") + 1).toLowerCase();
  return KNOWN_EXTENSIONLESS_FILES.has(base);
}

/** 线性剥离尾部 ` (...)` 说明，避免嵌套空白回溯。 */
function stripTrailingNote(s: string): string {
  if (!s.endsWith(")")) return s;
  const openIdx = s.lastIndexOf(" (");
  if (openIdx <= 0) return s;
  const inner = s.slice(openIdx + 2, -1);
  if (inner.includes(")")) return s;
  return s.slice(0, openIdx).trimEnd();
}

interface TurnFileChange {
  path: string;
  added: number;
  removed: number;
  /** 从本轮工具输出中捕获的原始单文件 unified diff（供提交后或非 Git 目录回落审阅）。 */
  diff?: string;
}

interface TurnChangesSummary {
  files: TurnFileChange[];
  totalAdded: number;
  totalRemoved: number;
}

/** 线性剥离句末标点与不成对的外围括号，保留 `src/app/(group)/page.tsx` 这类路径内合法括号。 */
function stripOuterPathPunctuation(input: string): string {
  let s = input.trim();
  while (s.length > 0 && /[,。.]/.test(s[s.length - 1]!)) {
    s = s.slice(0, -1).trimEnd();
  }
  let openCount = 0;
  let closeCount = 0;
  for (let i = 0; i < s.length; i += 1) {
    if (s[i] === "(") openCount += 1;
    else if (s[i] === ")") closeCount += 1;
  }
  while (closeCount > openCount && s.endsWith(")")) {
    s = s.slice(0, -1).trimEnd();
    closeCount -= 1;
  }
  while (openCount > closeCount && s.startsWith("(")) {
    s = s.slice(1).trimStart();
    openCount -= 1;
  }
  while (s.length > 0 && /[,。.]/.test(s[s.length - 1]!)) {
    s = s.slice(0, -1).trimEnd();
  }
  return s;
}

/** 归一化候选路径：先做长度上限防护杜绝正则回溯，支持 `$` / `(route)` / 单空格与常见无后缀根文件。 */
function normalizeCandidatePath(raw: string, sessionCwd?: string | null): string | null {
  if (!raw || raw.length > 1024) return null;
  let s = raw.trim();
  if (!s) return null;
  if (
    s.length >= 2 &&
    ((s.startsWith("`") && s.endsWith("`")) ||
      (s.startsWith("'") && s.endsWith("'")) ||
      (s.startsWith('"') && s.endsWith('"')))
  ) {
    s = s.slice(1, -1).trim();
  }
  const bulletIdx = s.indexOf(" · ");
  if (bulletIdx >= 0) s = s.slice(0, bulletIdx).trimEnd();
  s = stripOuterPathPunctuation(
    stripTrailingNote(s)
      .replace(/:L?\d+(?::\d+|-L?\d+)?$/i, "")
      .replace(/\\/g, "/"),
  );
  if (!s || s.length > 260) return null;
  if (/^https?:\/\//i.test(s) || /[\r\n\t]/.test(s)) return null;
  if (BAD_PATH_CHAR_RE.test(s) || s.includes("$(")) return null;
  if (SENTENCE_END_RE.test(s)) return null;
  const hasSlash = s.includes("/");
  const base = hasSlash ? s.slice(s.lastIndexOf("/") + 1) : s;
  const hasExt = FILE_EXT_RE.test(base) && !base.startsWith(".");
  const isDotfile = base.startsWith(".") && base.length > 1 && !/\s/.test(base);
  const isAbsOrExplicitRel =
    s.startsWith("./") || s.startsWith("../") || s.startsWith("~/") || isAbsoluteFilePath(s);
  const isLikelyProseSlash =
    hasSlash &&
    !isAbsOrExplicitRel &&
    !hasExt &&
    !isDotfile &&
    !isKnownExtensionless(s) &&
    (/\s/.test(s) || s.split("/").length <= 2);
  if (isLikelyProseSlash) return null;
  if (!hasSlash && !hasExt && !isDotfile && !isKnownExtensionless(s)) return null;
  if (!hasSlash && /\s/.test(s)) return null;

  const cwd = sessionCwd?.replace(/\\/g, "/").replace(/\/+$/, "") ?? "";
  if (cwd && s.startsWith(`${cwd}/`)) {
    const rel = normalizeRelativePath(s.slice(cwd.length + 1).split("/"));
    if (rel) return rel;
  }
  if (!isAbsoluteFilePath(s)) {
    const rel = normalizeRelativePath(s.split("/"));
    if (rel) return rel;
    if (cwd && isAbsoluteFilePath(cwd)) {
      const abs = resolveRelativeFromDir(s, cwd);
      if (abs) return abs;
    }
    return s;
  }
  return s;
}

/** 从编辑工具的输入摘要中提取全部候选文件路径（O(F) 去重，支持多行/顿号/逗号与 apply_patch 头）。 */
function extractPathsFromInput(input: string, sessionCwd?: string | null): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  const push = (raw: string) => {
    const cleaned = normalizeCandidatePath(raw, sessionCwd);
    if (cleaned && !seen.has(cleaned)) {
      seen.add(cleaned);
      out.push(cleaned);
    }
  };

  for (const match of input.matchAll(APPLY_PATCH_FILE_RE)) {
    if (match[1]) push(match[1]);
  }
  if (out.length > 0) return out;

  for (const rawLine of input.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("@@") || line.startsWith("diff --git ")) continue;
    const stripped = line
      .replace(INPUT_VERB_RE, "")
      .replace(/\s+等\s+\d+\s+个文件$/, "")
      .replace(LINE_NOTE_RE, "")
      .trim();
    const beforeCount = out.length;
    // Codex file_change_summary 用中文顿号「、」拼接多文件路径。
    for (const part of stripped.split(/[、,]/)) {
      push(part);
    }
    if (out.length > beforeCount) continue;
    for (const token of stripped.split(/\s+/)) {
      const candidate = token.replace(/[,:;。.]$/, "");
      if (candidate.includes("/") || FILE_EXT_RE.test(candidate)) {
        push(candidate);
        break;
      }
    }
  }
  return out;
}

const OUTPUT_PATH_GLOBAL_RE = new RegExp(OUTPUT_PATH_RE.source, "gi");

/** 从非 unified-diff 格式的编辑工具输出提取文件路径与 `(+A/-D)` 行数统计（线性 O(n) 无回溯）。 */
function extractOutputHint(
  output: string,
  sessionCwd?: string | null,
): { path: string; added: number; removed: number }[] {
  const results: { path: string; added: number; removed: number }[] = [];
  const seen = new Set<string>();
  const addResult = (path: string, added: number, removed: number) => {
    if (seen.has(path)) return;
    seen.add(path);
    results.push({ path, added, removed });
  };
  // 代理对安全扫描首尾窗口（总上限 64KB），兼顾大输出尾部的编辑记录且杜绝截断劈裂代理对。
  const chunks =
    output.length > 65_536
      ? [safeSlice(output, 32_768), safeSliceFromEnd(output, 32_768)]
      : [output];
  for (const chunk of chunks) {
    let prevPairEnd = 0;
    for (const pairMatch of chunk.matchAll(EDIT_STATS_PAIR_RE)) {
      const idx = pairMatch.index ?? 0;
      const sliceStart = Math.max(prevPairEnd, idx - 160);
      prevPairEnd = idx + pairMatch[0].length;
      const before = chunk.slice(sliceStart, idx).trimEnd();
      let lastEnd = -1;
      for (const prefixMatch of before.matchAll(STATS_PREFIX_GLOBAL_RE)) {
        lastEnd = (prefixMatch.index ?? 0) + prefixMatch[0].length;
      }
      const rawCandidate =
        lastEnd >= 0 ? before.slice(lastEnd).replace(LINE_NOTE_RE, "").trim() : "";
      const p = rawCandidate ? normalizeCandidatePath(rawCandidate, sessionCwd) : null;
      if (p) {
        addResult(p, parseLineStat(pairMatch[1]), parseLineStat(pairMatch[2]));
      }
    }
    for (const pathMatch of chunk.matchAll(OUTPUT_PATH_GLOBAL_RE)) {
      const rawPath = pathMatch[1] ?? pathMatch[2];
      if (!rawPath) continue;
      const p = normalizeCandidatePath(rawPath, sessionCwd);
      if (p) addResult(p, 0, 0);
    }
    // 兼容 Codex `file_change_output` 在无 diff 文件处直接输出的独立路径段落（未加引号且含空白视为正文说明跳过）。
    for (const seg of chunk.split(/\n{2,}/)) {
      const trimmed = seg.trim();
      if (!trimmed || trimmed.includes("\n")) continue;
      if (OUTPUT_PROSE_PREFIX_RE.test(trimmed)) continue;
      const quoted =
        trimmed.length >= 2 &&
        ((trimmed.startsWith("`") && trimmed.endsWith("`")) ||
          (trimmed.startsWith("'") && trimmed.endsWith("'")) ||
          (trimmed.startsWith('"') && trimmed.endsWith('"')));
      if (!quoted && /\s/.test(trimmed)) continue;
      const p = normalizeCandidatePath(trimmed, sessionCwd);
      if (p) addResult(p, 0, 0);
    }
  }
  return results;
}

function extractBlockBody(block: DiffFileBlock): string | undefined {
  if (block.lines.length === 0) return undefined;
  // parseUnifiedDiff 已在 line.text 中保留前导 `+` / `-` / ` `，只取正文行便于同文件多次编辑归并在单文件头下。
  return block.lines.map((line) => line.text).join("\n");
}

/** 汇总单轮中所有编辑类工具涉及的变更文件、增删行数与可供审阅的单文件 Diff。 */
export function collectTurnFileChanges(
  parts: readonly Part[],
  sessionCwd?: string | null,
): TurnChangesSummary {
  const byPath = new Map<
    string,
    { path: string; added: number; removed: number; bodies: string[] }
  >();
  const addEntry = (path: string, added: number, removed: number, body?: string) => {
    const normalized = normalizeCandidatePath(path, sessionCwd);
    if (!normalized) return;
    const prev = byPath.get(normalized);
    if (prev) {
      prev.added += added;
      prev.removed += removed;
      if (body) prev.bodies.push(body);
    } else {
      byPath.set(normalized, {
        path: normalized,
        added,
        removed,
        bodies: body ? [body] : [],
      });
    }
  };

  for (const part of parts) {
    if (part.kind !== "tool" || part.ok === false) continue;
    // 仅统计真正的编辑类工具，绝不把 `execute`/`read` 执行 `git show`/`git diff` 输出的只读 diff 误报成“修改了文件”。
    if (!EDIT_TOOL_RE.test(part.name.trim())) continue;
    const output = part.output ?? "";
    const inputPaths = extractPathsFromInput(part.input, sessionCwd);
    const fallbackPath = inputPaths[0] ?? "";
    const hasDiff =
      output.length > 0 &&
      output.length <= 200_000 &&
      (DIFF_GIT_RE.test(output) || DIFF_HUNK_RE.test(output));

    const diffPaths = new Set<string>();
    if (hasDiff) {
      const blocks = parseUnifiedDiff(output, fallbackPath);
      for (const b of blocks) {
        if (b.synthetic) continue;
        const norm = normalizeCandidatePath(b.path, sessionCwd);
        if (!norm) continue;
        diffPaths.add(norm);
        addEntry(norm, b.added, b.removed, extractBlockBody(b));
      }
    }

    // 即使 unified diff 提取到了部分文件，也补齐同一次调用中无 diff 的新建/改写文件，避免少统计。
    for (const hint of extractOutputHint(output, sessionCwd)) {
      if (!diffPaths.has(hint.path)) {
        addEntry(hint.path, hint.added, hint.removed);
        diffPaths.add(hint.path);
      }
    }
    for (const p of inputPaths) {
      if (!diffPaths.has(p)) {
        addEntry(p, 0, 0);
        diffPaths.add(p);
      }
    }
  }

  const files: TurnFileChange[] = [];
  let totalAdded = 0;
  let totalRemoved = 0;
  for (const item of byPath.values()) {
    const diff =
      item.bodies.length > 0
        ? `--- a/${item.path}\n+++ b/${item.path}\n${item.bodies.join("\n")}`
        : undefined;
    files.push({
      path: item.path,
      added: item.added,
      removed: item.removed,
      ...(diff ? { diff } : {}),
    });
    totalAdded += item.added;
    totalRemoved += item.removed;
  }
  return { files, totalAdded, totalRemoved };
}

function splitFileLabel(path: string): { dir: string; name: string } {
  const normalized = path.replace(/\\/g, "/");
  const idx = normalized.lastIndexOf("/");
  if (idx < 0) return { dir: "", name: normalized };
  return { dir: normalized.slice(0, idx), name: normalized.slice(idx + 1) };
}

export const TurnChangesBar = memo(function TurnChangesBar(props: {
  sessionId: string;
  parts: readonly Part[];
  gitBaseSha?: string;
  gitHeadSha?: string;
  open?: boolean;
  onToggle?: () => void;
}) {
  const { sessionId, parts, gitBaseSha, gitHeadSha } = props;
  const sessionCwd = useMesh((s) => sessionById(s.sessions, sessionId)?.cwd ?? null);
  const [localOpen, setLocalOpen] = useState(false);
  useEffect(() => {
    setLocalOpen(false);
  }, [sessionId]);
  const open = props.onToggle ? Boolean(props.open) : localOpen;
  const wrapRef = useRef<HTMLDivElement>(null);
  const summary = useMemo(() => collectTurnFileChanges(parts, sessionCwd), [parts, sessionCwd]);

  if (summary.files.length === 0) return null;
  const hasStats = summary.totalAdded > 0 || summary.totalRemoved > 0;
  const commitShort = gitHeadSha ? gitHeadSha.slice(0, 7) : null;

  return (
    <div ref={wrapRef} className={styles.wrap} data-turn-changes>
      <button
        type="button"
        className={styles.head}
        aria-expanded={open}
        onClick={(e) => {
          if (open) anchorChatCollapse(e.currentTarget, wrapRef.current);
          else releaseChatStick(e.currentTarget, wrapRef.current);
          if (props.onToggle) props.onToggle();
          else setLocalOpen((v) => !v);
        }}
      >
        <Icon name="branch" size={14} className={styles.ico} />
        <span className={styles.label}>修改了 {summary.files.length} 个文件</span>
        {hasStats ? (
          <span className={styles.stats}>
            {summary.totalAdded > 0 ? (
              <span className={styles.add}>+{formatLineCount(summary.totalAdded)}</span>
            ) : null}
            {summary.totalRemoved > 0 ? (
              <span className={styles.del}>-{formatLineCount(summary.totalRemoved)}</span>
            ) : null}
          </span>
        ) : null}
        <span className={styles.hint}>
          {open ? "点击审阅 Diff" : commitShort ? `已提交 ${commitShort}` : "查看变更"}
        </span>
        <Icon name={open ? "chevD" : "chevR"} size={13} className={styles.chev} />
      </button>
      {open ? (
        <div className={styles.list}>
          {summary.files.map((file, idx) => {
            const { dir, name } = splitFileLabel(file.path);
            const displayPath = safeDisplayText(file.path);
            const displayName = safeDisplayText(name);
            const displayDir = safeDisplayText(dir);
            const external = isAbsoluteFilePath(file.path);
            const openDiffFirst = !external || Boolean(file.diff);
            const sharedOpts = {
              fallbackDiff: file.diff,
              gitBaseSha,
              gitHeadSha,
              reviewFiles: summary.files,
              reviewIndex: idx,
            };
            return (
              <div key={file.path} className={styles.rowWrap}>
                <button
                  type="button"
                  className={styles.row}
                  title={
                    openDiffFirst ? `审阅 ${displayPath} 的代码变更` : `打开文件 ${displayPath}`
                  }
                  onClick={() =>
                    openWorkspaceFile(sessionId, file.path, undefined, undefined, {
                      ...sharedOpts,
                      ...(openDiffFirst ? { initialDiff: true } : {}),
                    })
                  }
                >
                  <span className={styles.fileText}>
                    <bdi className={styles.name}>{displayName}</bdi>
                    {displayDir ? <bdi className={styles.dir}>{displayDir}</bdi> : null}
                  </span>
                  <span className={styles.rowRight}>
                    {file.added > 0 || file.removed > 0 ? (
                      <span className={styles.stats}>
                        {file.added > 0 ? (
                          <span className={styles.add}>+{formatLineCount(file.added)}</span>
                        ) : null}
                        {file.removed > 0 ? (
                          <span className={styles.del}>-{formatLineCount(file.removed)}</span>
                        ) : null}
                      </span>
                    ) : null}
                    <span className={styles.diffTag}>{openDiffFirst ? "Diff" : "查看"}</span>
                  </span>
                </button>
                {openDiffFirst ? (
                  <button
                    type="button"
                    className={styles.srcBtn}
                    title={`查看源文件 ${displayPath}`}
                    aria-label={`查看源文件 ${displayPath}`}
                    onClick={() =>
                      openWorkspaceFile(sessionId, file.path, undefined, undefined, sharedOpts)
                    }
                  >
                    <Icon name="file" size={13} />
                  </button>
                ) : null}
              </div>
            );
          })}
        </div>
      ) : null}
    </div>
  );
});
