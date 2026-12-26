// 回合变更文件汇总卡片：完整提取 Claude / Codex / Antigravity 本轮编辑的全部文件与增删统计，点击直达工作区 Diff 审阅页。

import { memo, useMemo, useRef, useState } from "react";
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
  /^(?:edit|write|edit_file|write_file|create_file|delete_file|update_file|replace_file_content|multi_replace_file_content|str_replace_editor|multiedit|notebookedit|delete|move|patch|apply_patch|file_change)$/i;
const DIFF_HUNK_RE = /^@@\s+-\d+(?:,\d+)?\s+\+\d+(?:,\d+)?\s+@@/m;
const DIFF_GIT_RE = /^diff --git /m;
const INPUT_VERB_RE =
  /^(?:Edit|Edited|Editing|Write|Wrote|Writing|Create|Created|Creating|Update|Updated|Modify|Modified|MultiEdit|NotebookEdit|Delete|Deleted|Move|Moved|Patch|Patched|编辑|写入|新建|创建|修改|删除)\s+/i;
const APPLY_PATCH_FILE_RE = /^\*\*\*\s+(?:Update|Add|Delete)\s+File:\s+(.+)$/gm;
const OUTPUT_EDIT_STATS_RE =
  /(?:in|to|file)\s+`?([^\s`'",;()]+(?:\/[^\s`'",;()]+|\.[a-zA-Z0-9]{1,12}))`?[\s\S]{0,80}?\(\+(\d+)\/-(\d+)/i;
const OUTPUT_PATH_RE =
  /(?:Made\s+\d+\s+replacement\w*\s+in|Applied\s+\d+\s+edit\w*[^/\n]*\bin|Created\s+file|Wrote(?:\s+\d+\s+lines?)?\s+to|Updated\s+file|Edited)\s+`?([^\s`'",;()]+)`?/i;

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

/** 归一化候选路径：剥离反引号、引号、尾缀说明与当前会话 cwd 前缀，使绝对与相对路径指向同一文件。 */
function normalizeCandidatePath(raw: string, sessionCwd?: string | null): string | null {
  let s = raw
    .trim()
    .replace(/^`([^`]*)`$/, "$1")
    .replace(/^['"](.*)['"]$/, "$1")
    .replace(/\s+\([^)]*\)\s*$/, "")
    .replace(/\s+·\s+.*$/, "")
    .replace(/:L?\d+(?::\d+|-L?\d+)?$/i, "")
    .replace(/\\/g, "/")
    .trim();
  if (!s || s.length > 260) return null;
  if (/^https?:\/\//i.test(s) || /[|;&<>`"'$()]/.test(s)) return null;
  if (/\s/.test(s)) return null;
  if (!s.includes("/") && !s.includes(".")) return null;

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

/** 从编辑工具的输入摘要中提取全部候选文件路径（支持多文件顿号/逗号/换行与 apply_patch 头）。 */
function extractPathsFromInput(input: string, sessionCwd?: string | null): string[] {
  const out: string[] = [];
  const push = (raw: string) => {
    const cleaned = normalizeCandidatePath(raw, sessionCwd);
    if (cleaned && !out.includes(cleaned)) out.push(cleaned);
  };

  for (const match of input.matchAll(APPLY_PATCH_FILE_RE)) {
    if (match[1]) push(match[1]);
  }
  if (out.length > 0) return out;

  const firstLine = input.trim().split("\n")[0]?.trim() ?? "";
  if (!firstLine) return out;
  const stripped = firstLine
    .replace(INPUT_VERB_RE, "")
    .replace(/\s+等\s+\d+\s+个文件$/, "")
    .trim();

  // Codex file_change_summary 用中文顿号「、」拼接多文件路径。
  for (const part of stripped.split(/[、,]/)) {
    push(part);
  }
  if (out.length > 0) return out;

  // 若首行包含动词加路径加额外说明（如 `Edit foo/bar.py starting at line 10`），取首个合法路径片段。
  for (const token of stripped.split(/\s+/)) {
    const candidate = token.replace(/[,:;。.]$/, "");
    if (candidate.includes("/") || /\.[a-zA-Z0-9]{1,10}$/.test(candidate)) {
      push(candidate);
      break;
    }
  }
  return out;
}

/** 从非 unified-diff 格式的编辑工具输出提取文件路径与 `(+A/-D)` 行数统计。 */
function extractOutputHint(
  output: string,
  sessionCwd?: string | null,
): { path: string; added: number; removed: number }[] {
  const results: { path: string; added: number; removed: number }[] = [];
  const statsMatch = OUTPUT_EDIT_STATS_RE.exec(output);
  if (statsMatch?.[1]) {
    const p = normalizeCandidatePath(statsMatch[1], sessionCwd);
    if (p) {
      results.push({
        path: p,
        added: Number.parseInt(statsMatch[2] ?? "0", 10) || 0,
        removed: Number.parseInt(statsMatch[3] ?? "0", 10) || 0,
      });
      return results;
    }
  }
  const pathMatch = OUTPUT_PATH_RE.exec(output);
  if (pathMatch?.[1]) {
    const p = normalizeCandidatePath(pathMatch[1], sessionCwd);
    if (p) results.push({ path: p, added: 0, removed: 0 });
  }
  // 兼容 Codex `file_change_output` 在无 diff 文件处直接输出的独立路径段落。
  for (const seg of output.split(/\n{2,}/)) {
    const trimmed = seg.trim();
    if (!trimmed || trimmed.includes("\n")) continue;
    const p = normalizeCandidatePath(trimmed, sessionCwd);
    if (p && !results.some((r) => r.path === p)) {
      results.push({ path: p, added: 0, removed: 0 });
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
}) {
  const { sessionId, parts, gitBaseSha, gitHeadSha } = props;
  const sessionCwd = useMesh((s) => sessionById(s.sessions, sessionId)?.cwd ?? null);
  const [open, setOpen] = useState(false);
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
          setOpen((v) => !v);
        }}
      >
        <Icon name="branch" size={14} className={styles.ico} />
        <span className={styles.label}>修改了 {summary.files.length} 个文件</span>
        {hasStats ? (
          <span className={styles.stats}>
            {summary.totalAdded > 0 ? (
              <span className={styles.add}>+{summary.totalAdded}</span>
            ) : null}
            {summary.totalRemoved > 0 ? (
              <span className={styles.del}>-{summary.totalRemoved}</span>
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
                  title={openDiffFirst ? `审阅 ${file.path} 的代码变更` : `打开文件 ${file.path}`}
                  onClick={() =>
                    openWorkspaceFile(sessionId, file.path, undefined, undefined, {
                      ...sharedOpts,
                      ...(openDiffFirst ? { initialDiff: true } : {}),
                    })
                  }
                >
                  <span className={styles.fileText}>
                    <span className={styles.name}>{name}</span>
                    {dir ? <span className={styles.dir}>{dir}</span> : null}
                  </span>
                  <span className={styles.rowRight}>
                    {file.added > 0 || file.removed > 0 ? (
                      <span className={styles.stats}>
                        {file.added > 0 ? <span className={styles.add}>+{file.added}</span> : null}
                        {file.removed > 0 ? (
                          <span className={styles.del}>-{file.removed}</span>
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
                    title={`查看源文件 ${file.path}`}
                    aria-label={`查看源文件 ${file.path}`}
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
