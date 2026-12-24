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
const utf8Encoder = new TextEncoder();
const utf8Decoder = new TextDecoder("utf-8");

function findClosingQuote(raw: string, startQuote = 0): number {
  let i = startQuote + 1;
  while (i < raw.length) {
    const ch = raw.charCodeAt(i);
    if (ch === 34) return i;
    if (ch === 92) {
      i += 2;
      continue;
    }
    i += 1;
  }
  return -1;
}

/** 解码 Git C 风格引号与八进制 UTF-8 字节转义，并剥离 `---`/`+++` 行尾的 `\t` 时间戳。 */
export function unquoteGitPath(raw: string): string {
  const leadTrimmed = raw.replace(/^ +/, "");
  if (!leadTrimmed) return "";
  if (leadTrimmed.startsWith('"')) {
    const closeIdx = findClosingQuote(leadTrimmed, 0);
    if (closeIdx > 0) {
      const inner = leadTrimmed.slice(1, closeIdx);
      const bytes: number[] = [];
      let i = 0;
      while (i < inner.length) {
        const slash = inner.indexOf("\\", i);
        if (slash === -1) {
          for (const b of utf8Encoder.encode(inner.slice(i))) bytes.push(b);
          break;
        }
        if (slash > i) {
          for (const b of utf8Encoder.encode(inner.slice(i, slash))) bytes.push(b);
        }
        if (slash + 1 >= inner.length) {
          bytes.push(92);
          break;
        }
        const firstCode = inner.charCodeAt(slash + 1);
        if (firstCode >= 48 && firstCode <= 55) {
          let val = 0;
          let digits = 0;
          while (digits < 3 && slash + 1 + digits < inner.length) {
            const c = inner.charCodeAt(slash + 1 + digits);
            if (c < 48 || c > 55) break;
            val = (val << 3) | (c - 48);
            digits += 1;
          }
          bytes.push(val & 0xff);
          i = slash + 1 + digits;
          continue;
        }
        const esc = inner[slash + 1];
        if (esc === "a") bytes.push(7);
        else if (esc === "b") bytes.push(8);
        else if (esc === "f") bytes.push(12);
        else if (esc === "n") bytes.push(10);
        else if (esc === "r") bytes.push(13);
        else if (esc === "t") bytes.push(9);
        else if (esc === "v") bytes.push(11);
        else if (esc === "\\") bytes.push(92);
        else if (esc === '"') bytes.push(34);
        else if (esc) {
          for (const b of utf8Encoder.encode(esc)) bytes.push(b);
        }
        i = slash + 2;
      }
      return utf8Decoder.decode(new Uint8Array(bytes));
    }
  }
  const tabIdx = leadTrimmed.indexOf("\t");
  const withoutTs = tabIdx >= 0 ? leadTrimmed.slice(0, tabIdx) : leadTrimmed.replace(/ +$/, "");
  return withoutTs;
}

function stripPrefix(raw: string, side?: "a" | "b"): string {
  const unquoted = unquoteGitPath(raw);
  if (unquoted === "/dev/null") return "";
  if (side === "a") return unquoted.startsWith("a/") ? unquoted.slice(2) : unquoted;
  if (side === "b") return unquoted.startsWith("b/") ? unquoted.slice(2) : unquoted;
  if (unquoted.startsWith("a/") || unquoted.startsWith("b/")) return unquoted.slice(2);
  return unquoted;
}

/** 解析 `diff --git`（兼容引号、含空格路径与无前缀）及 `diff --cc` / `diff --combined` 文件头。 */
export function parseDiffGitHeader(line: string): { oldPath: string; newPath: string } | null {
  if (line.startsWith("diff --cc ") || line.startsWith("diff --combined ")) {
    const rest = line.slice(line.startsWith("diff --cc ") ? 10 : 16);
    const p = unquoteGitPath(rest);
    if (!p) return null;
    const clean = p === "/dev/null" ? "" : p;
    return { oldPath: clean, newPath: clean };
  }
  if (!line.startsWith("diff --git ")) return null;
  const rest = line.slice(11).replace(/^ +/, "");
  if (!rest) return null;

  if (rest.startsWith('"')) {
    const close1 = findClosingQuote(rest, 0);
    if (close1 > 0) {
      const oldPath = stripPrefix(rest.slice(0, close1 + 1), "a");
      const newPath = stripPrefix(rest.slice(close1 + 1), "b");
      return { oldPath, newPath };
    }
  }

  if (rest.endsWith('"')) {
    let searchFrom = 0;
    while (searchFrom < rest.length) {
      const quoteStart = rest.indexOf(' "', searchFrom);
      if (quoteStart === -1) break;
      if (findClosingQuote(rest, quoteStart + 1) === rest.length - 1) {
        const oldPath = stripPrefix(rest.slice(0, quoteStart), "a");
        const newPath = stripPrefix(rest.slice(quoteStart + 1), "b");
        return { oldPath, newPath };
      }
      searchFrom = quoteStart + 2;
    }
  }

  if (rest.startsWith("a/") && rest.length >= 7 && (rest.length - 1) % 2 === 0) {
    const mid = (rest.length - 1) / 2;
    const candidate = rest.slice(2, mid);
    if (rest[mid] === " " && rest.slice(mid + 1) === `b/${candidate}`) {
      return { oldPath: candidate, newPath: candidate };
    }
  }
  if (rest.length >= 3 && (rest.length - 1) % 2 === 0) {
    const mid = (rest.length - 1) / 2;
    if (rest[mid] === " " && rest.slice(0, mid) === rest.slice(mid + 1)) {
      const p = stripPrefix(rest.slice(0, mid), "a");
      return { oldPath: p, newPath: p };
    }
  }

  const bSep = rest.indexOf(" b/");
  if (bSep > 0) {
    return {
      oldPath: stripPrefix(rest.slice(0, bSep), "a"),
      newPath: stripPrefix(rest.slice(bSep + 1), "b"),
    };
  }

  const sp = rest.indexOf(" ");
  if (sp > 0) {
    return {
      oldPath: stripPrefix(rest.slice(0, sp), "a"),
      newPath: stripPrefix(rest.slice(sp + 1), "b"),
    };
  }
  return null;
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
  const normalized = raw.replace(/\r\n?/g, "\n");
  const trimmedEnd = normalized.endsWith("\n") ? normalized.slice(0, -1) : normalized;
  if (!trimmedEnd) return [];
  const rawLines = trimmedEnd.split("\n");
  const blocks: DiffFileBlock[] = [];
  let current: DiffFileBlock | null = null;
  let oldNo = 0;
  let newNo = 0;
  let oldRem = 0;
  let newRem = 0;
  let inHunk = false;
  let sawMinusHeader = false;
  let sawHunk = false;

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
    } else {
      if (!current.path && path) current.path = path;
      if (hasHeader) current.hasFileHeader = true;
    }
    return current;
  };

  const syncHunkEnd = (idx: number) => {
    if (oldRem === 0 && newRem === 0 && !(rawLines[idx + 1] ?? "").startsWith("\\")) {
      inHunk = false;
    }
  };

  for (let i = 0; i < rawLines.length; i += 1) {
    const line = rawLines[i] ?? "";
    const gitHeader = parseDiffGitHeader(line);
    if (gitHeader) {
      if (current) blocks.push(finalizeBlock(current, blocks.length));
      current = {
        key: "",
        path: gitHeader.newPath || gitHeader.oldPath || fallbackPath,
        added: 0,
        removed: 0,
        lines: [],
        hasFileHeader: true,
        synthetic: false,
      };
      inHunk = false;
      sawMinusHeader = false;
      sawHunk = false;
      oldNo = 0;
      newNo = 0;
      oldRem = 0;
      newRem = 0;
      continue;
    }

    const insideActiveHunk = inHunk && (oldRem > 0 || newRem > 0 || line.startsWith("\\"));
    if (!insideActiveHunk && line.startsWith("--- ")) {
      const p = stripPrefix(line.slice(4));
      // 仅当当前块已见过 `--- ` 或已进入过 hunk 时才封口开新块，避免 `diff --git a/old b/new` 重命名修改裂变成双卡片。
      if (current && (sawMinusHeader || sawHunk)) {
        blocks.push(finalizeBlock(current, blocks.length));
        current = null;
        inHunk = false;
        sawHunk = false;
        oldRem = 0;
        newRem = 0;
      }
      ensureBlock(p || fallbackPath, true);
      sawMinusHeader = true;
      continue;
    }

    if (!insideActiveHunk && line.startsWith("+++ ")) {
      const p = stripPrefix(line.slice(4));
      const b = ensureBlock(p || fallbackPath, true);
      if (p) b.path = p;
      b.hasFileHeader = true;
      continue;
    }

    const hunk = !insideActiveHunk ? HUNK_RE.exec(line) : null;
    if (hunk) {
      const b = ensureBlock(fallbackPath, false);
      oldNo = Number.parseInt(hunk[1] ?? "0", 10);
      oldRem = hunk[2] !== undefined ? Number.parseInt(hunk[2], 10) : 1;
      newNo = Number.parseInt(hunk[3] ?? "0", 10);
      newRem = hunk[4] !== undefined ? Number.parseInt(hunk[4], 10) : 1;
      inHunk = true;
      sawHunk = true;
      b.lines.push({
        kind: "hunk",
        oldLine: null,
        newLine: null,
        text: line,
        targetLine: null,
      });
      syncHunkEnd(i);
      continue;
    }

    if (!inHunk) {
      if (
        line.startsWith("index ") ||
        line.startsWith("new file ") ||
        line.startsWith("deleted file ") ||
        line.startsWith("similarity index ") ||
        line.startsWith("dissimilarity index ") ||
        line.startsWith("rename ") ||
        line.startsWith("copy ") ||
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
      if (line === "" && (!current || sawHunk)) continue;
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
      syncHunkEnd(i);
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
      syncHunkEnd(i);
    } else if (inHunk && line.startsWith("\\")) {
      b.lines.push({
        kind: "meta",
        oldLine: null,
        newLine: null,
        text: line,
        targetLine: null,
      });
      syncHunkEnd(i);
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
      syncHunkEnd(i);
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
