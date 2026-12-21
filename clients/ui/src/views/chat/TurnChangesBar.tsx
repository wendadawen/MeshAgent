// 回合变更文件汇总条：从已结束回合的编辑类工具中提取变更文件与增删行统计，支持展开与一键打开文件。

import { memo, useMemo, useState } from "react";
import { parseUnifiedDiff } from "../../components/diffParser";
import { Icon } from "../../components/Icon";
import { handleMarkdownLink } from "../../state/linkRouter";
import type { Part } from "../../state/types";
import styles from "./TurnChangesBar.module.css";

const EDIT_TOOL_RE = /^(?:edit|write|multiedit|notebookedit|delete|move|patch|apply_patch)$/i;
const DIFF_HUNK_RE = /^@@\s+-\d+(?:,\d+)?\s+\+\d+(?:,\d+)?\s+@@/m;
const DIFF_GIT_RE = /^diff --git /m;
const INPUT_VERB_RE = /^(?:Edit|Write|MultiEdit|NotebookEdit|Delete|Move|Patch)\s+/i;

export interface TurnFileChange {
  path: string;
  added: number;
  removed: number;
}

export interface TurnChangesSummary {
  files: TurnFileChange[];
  totalAdded: number;
  totalRemoved: number;
}

/** 从编辑工具输入文本中提取干净文件路径（拒绝多行脚本或含 shell 管道/空白的非法串）。 */
function extractPathFromInput(input: string): string | null {
  const firstLine = input.trim().split("\n")[0]?.trim() ?? "";
  if (!firstLine) return null;
  const cleaned = firstLine
    .replace(INPUT_VERB_RE, "")
    .replace(/^`([^`]*)`$/, "$1")
    .replace(/^['"](.*)['"]$/, "$1")
    .trim();
  if (!cleaned || cleaned.length > 240) return null;
  if (/[\s|;&<>`"'$()]/.test(cleaned)) return null;
  if (!cleaned.includes("/") && !cleaned.includes(".")) return null;
  return cleaned;
}

/** 汇总单轮中所有编辑类工具涉及的变更文件与增删行数。 */
export function collectTurnFileChanges(parts: readonly Part[]): TurnChangesSummary {
  const byPath = new Map<string, TurnFileChange>();
  const addEntry = (path: string, added: number, removed: number) => {
    const normalized = path.trim();
    if (!normalized) return;
    const prev = byPath.get(normalized);
    if (prev) {
      prev.added += added;
      prev.removed += removed;
    } else {
      byPath.set(normalized, { path: normalized, added, removed });
    }
  };

  for (const part of parts) {
    if (part.kind !== "tool" || part.ok === false) continue;
    const isEditTool = EDIT_TOOL_RE.test(part.name.trim());
    const output = part.output ?? "";
    const hasDiff =
      output.length > 0 &&
      output.length <= 200_000 &&
      (DIFF_GIT_RE.test(output) || (isEditTool && DIFF_HUNK_RE.test(output)));

    if (hasDiff) {
      const fallback = extractPathFromInput(part.input) ?? "";
      const blocks = parseUnifiedDiff(output, fallback);
      let recorded = false;
      for (const b of blocks) {
        if (b.synthetic) continue;
        addEntry(b.path, b.added, b.removed);
        recorded = true;
      }
      if (recorded) continue;
    }

    if (isEditTool) {
      const fallback = extractPathFromInput(part.input);
      if (fallback) addEntry(fallback, 0, 0);
    }
  }

  const files = [...byPath.values()];
  let totalAdded = 0;
  let totalRemoved = 0;
  for (const f of files) {
    totalAdded += f.added;
    totalRemoved += f.removed;
  }
  return { files, totalAdded, totalRemoved };
}

function splitFileLabel(path: string): { dir: string; name: string } {
  const normalized = path.replace(/\\/g, "/");
  const idx = normalized.lastIndexOf("/");
  if (idx < 0) return { dir: "", name: normalized };
  return { dir: normalized.slice(0, idx + 1), name: normalized.slice(idx + 1) };
}

export const TurnChangesBar = memo(function TurnChangesBar(props: {
  sessionId: string;
  parts: readonly Part[];
}) {
  const { sessionId, parts } = props;
  const [open, setOpen] = useState(false);
  const summary = useMemo(() => collectTurnFileChanges(parts), [parts]);

  if (summary.files.length === 0) return null;
  const hasStats = summary.totalAdded > 0 || summary.totalRemoved > 0;

  return (
    <div className={styles.wrap} data-turn-changes>
      <button
        type="button"
        className={styles.head}
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
      >
        <Icon name="compose" size={13} className={styles.ico} />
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
        <Icon name={open ? "chevD" : "chevR"} size={12} className={styles.chev} />
      </button>
      {open ? (
        <div className={styles.list}>
          {summary.files.map((file) => {
            const { dir, name } = splitFileLabel(file.path);
            return (
              <button
                key={file.path}
                type="button"
                className={styles.row}
                title={`打开 ${file.path}`}
                onClick={() => handleMarkdownLink(sessionId, file.path)}
              >
                <span className={styles.path}>
                  {dir ? <span className={styles.dir}>{dir}</span> : null}
                  <span className={styles.name}>{name}</span>
                </span>
                {file.added > 0 || file.removed > 0 ? (
                  <span className={styles.stats}>
                    {file.added > 0 ? <span className={styles.add}>+{file.added}</span> : null}
                    {file.removed > 0 ? <span className={styles.del}>-{file.removed}</span> : null}
                  </span>
                ) : null}
              </button>
            );
          })}
        </div>
      ) : null}
    </div>
  );
});
