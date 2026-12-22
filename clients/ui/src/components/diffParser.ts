// 纯函数 unified diff 解析器：按文件切分、统计增删行数并计算旧/新双栏行号。

type DiffLineKind = "add" | "del" | "ctx" | "hunk" | "meta";

export interface ParsedDiffLine {
  kind: DiffLineKind;
  oldLine: number | null;
  newLine: number | null;
  text: string;
  /** 可选行的规范引用行号（优先取新侧行号，删除行取旧侧行号）。 */
  targetLine: number | null;
}

export interface DiffFileBlock {
  key: string;
  path: string;
  added: number;
  removed: number;
  lines: ParsedDiffLine[];
  hasFileHeader: boolean;
  /** 无原始文件路径时生成的合成块名（如 patch-1），不作为可打开文件。 */
  synthetic: boolean;
}

const HUNK_RE = /^@@\s+-(\d+)(?:,(\d+))?\s+\+(\d+)(?:,(\d+))?\s+@@/;
const DIFF_GIT_RE = /^diff --git a\/(.+?) b\/(.+)$/;

function stripPrefix(raw: string): string {
  const unquoted = raw.trim().replace(/^"(.*)"$/, "$1");
  if (unquoted === "/dev/null") return "";
  if (unquoted.startsWith("a/") || unquoted.startsWith("b/")) return unquoted.slice(2);
  return unquoted;
}

function finalizeBlock(block: DiffFileBlock, fallbackIdx: number): DiffFileBlock {
  if (!block.path) {
    block.path = `patch-${fallbackIdx + 1}`;
    block.synthetic = true;
  }
  if (!block.key) block.key = `${block.path}#${fallbackIdx}`;
  return block;
}

/** 将 raw unified diff 解析为结构化文件块列表（保留双栏行号与每个文件的 +A/-D 统计）。 */
export function parseUnifiedDiff(raw: string, fallbackPath = ""): DiffFileBlock[] {
  if (!raw) return [];
  const rawLines = raw.split("\n");
  const blocks: DiffFileBlock[] = [];
  let current: DiffFileBlock | null = null;
  let oldNo = 0;
  let newNo = 0;
  let oldRem = 0;
  let newRem = 0;
  let inHunk = false;

  const ensureBlock = (path: string, hasHeader: boolean): DiffFileBlock => {
    if (!current) {
      current = {
        key: "",
        path,
        added: 0,
        removed: 0,
        lines: [],
        hasFileHeader: hasHeader,
        synthetic: false,
      };
    } else if (!current.path && path) {
      current.path = path;
      current.hasFileHeader = current.hasFileHeader || hasHeader;
    }
    return current;
  };

  for (const line of rawLines) {
    const gitMatch = DIFF_GIT_RE.exec(line);
    if (gitMatch) {
      if (current) blocks.push(finalizeBlock(current, blocks.length));
      const newPath = (gitMatch[2] ?? "").replace(/^"(.*)"$/, "$1");
      current = {
        key: "",
        path: newPath || fallbackPath,
        added: 0,
        removed: 0,
        lines: [],
        hasFileHeader: true,
        synthetic: false,
      };
      inHunk = false;
      oldNo = 0;
      newNo = 0;
      oldRem = 0;
      newRem = 0;
      continue;
    }

    const insideActiveHunk = inHunk && (oldRem > 0 || newRem > 0);
    if (!insideActiveHunk && line.startsWith("--- ")) {
      const p = stripPrefix(line.slice(4));
      // 兼容没有 `diff --git` 头的拼接 diff：遇到新文件头（或上一块无 hunk 但换了路径）时先封口上一块，防止漏掉文件。
      if (current && (inHunk || (current.path && p && current.path !== p))) {
        blocks.push(finalizeBlock(current, blocks.length));
        current = null;
        inHunk = false;
        oldRem = 0;
        newRem = 0;
      }
      ensureBlock(p || fallbackPath, true);
      continue;
    }

    if (!insideActiveHunk && line.startsWith("+++ ")) {
      const p = stripPrefix(line.slice(4));
      const b = ensureBlock(p || fallbackPath, true);
      if (p) b.path = p;
      b.hasFileHeader = true;
      continue;
    }

    const hunk = HUNK_RE.exec(line);
    if (hunk) {
      const b = ensureBlock(fallbackPath, false);
      oldNo = Number.parseInt(hunk[1] ?? "0", 10);
      oldRem = hunk[2] !== undefined ? Number.parseInt(hunk[2], 10) : 1;
      newNo = Number.parseInt(hunk[3] ?? "0", 10);
      newRem = hunk[4] !== undefined ? Number.parseInt(hunk[4], 10) : 1;
      inHunk = true;
      b.lines.push({
        kind: "hunk",
        oldLine: null,
        newLine: null,
        text: line,
        targetLine: null,
      });
      continue;
    }

    if (!inHunk) {
      if (
        line.startsWith("index ") ||
        line.startsWith("new file ") ||
        line.startsWith("deleted file ") ||
        line.startsWith("similarity index ") ||
        line.startsWith("rename ") ||
        line.startsWith("old mode ") ||
        line.startsWith("new mode ") ||
        line.startsWith("Binary files ") ||
        line.startsWith("GIT binary patch")
      ) {
        const b = ensureBlock(fallbackPath, true);
        b.lines.push({
          kind: "meta",
          oldLine: null,
          newLine: null,
          text: line,
          targetLine: null,
        });
        continue;
      }
      if (line === "" && !current) continue;
    }

    const b = ensureBlock(fallbackPath, false);
    if (inHunk && line.startsWith("+")) {
      const curNew = newNo;
      newNo += 1;
      if (newRem > 0) newRem -= 1;
      b.added += 1;
      b.lines.push({
        kind: "add",
        oldLine: null,
        newLine: curNew,
        text: line,
        targetLine: curNew,
      });
    } else if (inHunk && line.startsWith("-")) {
      const curOld = oldNo;
      oldNo += 1;
      if (oldRem > 0) oldRem -= 1;
      b.removed += 1;
      b.lines.push({
        kind: "del",
        oldLine: curOld,
        newLine: null,
        text: line,
        targetLine: curOld,
      });
    } else if (inHunk && line.startsWith("\\")) {
      b.lines.push({
        kind: "meta",
        oldLine: null,
        newLine: null,
        text: line,
        targetLine: null,
      });
    } else if (inHunk) {
      const curOld = oldNo;
      const curNew = newNo;
      oldNo += 1;
      newNo += 1;
      if (oldRem > 0) oldRem -= 1;
      if (newRem > 0) newRem -= 1;
      b.lines.push({
        kind: "ctx",
        oldLine: curOld,
        newLine: curNew,
        text: line,
        targetLine: curNew,
      });
    } else {
      b.lines.push({
        kind: "meta",
        oldLine: null,
        newLine: null,
        text: line,
        targetLine: null,
      });
    }
  }

  if (current) blocks.push(finalizeBlock(current, blocks.length));
  return blocks;
}

/** 根据文件总数判断结构化文件块默认是否可折叠展示。 */
export function hasStructuredHeaders(blocks: readonly DiffFileBlock[]): boolean {
  return blocks.some((b) => b.hasFileHeader);
}
