// 纯函数 Diff 行内词级差异计算与左右分栏（Side-by-Side）配对引擎。

import type { ParsedDiffLine } from "./diffParser";

export interface WordDiffSegment {
  text: string;
  changed: boolean;
}

export interface WordDiffPair {
  oldSegments: WordDiffSegment[];
  newSegments: WordDiffSegment[];
}

export type SideBySideRow =
  | { kind: "span"; key: string; line: ParsedDiffLine }
  | {
      kind: "pair";
      key: string;
      left: ParsedDiffLine | null;
      right: ParsedDiffLine | null;
      leftIdx: number | null;
      rightIdx: number | null;
      wordDiff: WordDiffPair | null;
    };

export interface BlockDiffModel {
  wordDiffByIndex: Map<number, WordDiffSegment[]>;
  sideBySideRows: SideBySideRow[];
}

const MAX_WORD_DIFF_LINE_LEN = 500;
const MAX_BLOCK_PAIR_LINES = 80;
const MAX_LCS_TOKENS = 160;
const MAX_LCS_CELLS = 25_600;
const MIN_SIMILARITY_RATIO = 0.25;
const WORD_TOKEN_RE = /[\p{L}\p{N}_]+|\s+|[^\p{L}\p{N}_\s]/gu;

/** 剥离 unified diff 行首 `+` / `-` / ` ` 前缀，保持 `prefix + content === line.text` 无损。 */
export function splitDiffLinePrefix(
  line: ParsedDiffLine,
  text = line.text,
): { prefix: string; content: string } {
  const { kind } = line;
  if (kind === "add" && text.startsWith("+")) {
    return { prefix: "+", content: text.slice(1) };
  }
  if (kind === "del" && text.startsWith("-")) {
    return { prefix: "-", content: text.slice(1) };
  }
  if (kind === "ctx" && text.startsWith(" ")) {
    return { prefix: " ", content: text.slice(1) };
  }
  return { prefix: "", content: text };
}

function tokenizeWords(text: string): string[] {
  if (!text) return [];
  WORD_TOKEN_RE.lastIndex = 0;
  return text.match(WORD_TOKEN_RE) ?? [text];
}

function pushSegment(out: WordDiffSegment[], text: string, changed: boolean) {
  if (!text) return;
  const last = out[out.length - 1];
  if (last && last.changed === changed) {
    last.text += text;
  } else {
    out.push({ text, changed });
  }
}

function isWhitespaceToken(tok: string): boolean {
  return /^\s+$/.test(tok);
}

function measureNonWsLen(tokens: readonly string[]): number {
  let len = 0;
  for (const tok of tokens) {
    if (!isWhitespaceToken(tok)) len += tok.length;
  }
  return len;
}

function computeLcsMatches(
  oldMid: readonly string[],
  newMid: readonly string[],
): { oldMatched: Uint8Array; newMatched: Uint8Array } | null {
  const m = oldMid.length;
  const n = newMid.length;
  if (m === 0 || n === 0) {
    return { oldMatched: new Uint8Array(m), newMatched: new Uint8Array(n) };
  }
  if (m > MAX_LCS_TOKENS || n > MAX_LCS_TOKENS || m * n > MAX_LCS_CELLS) {
    return null;
  }
  const cols = n + 1;
  const dp = new Uint16Array((m + 1) * cols);
  for (let i = m - 1; i >= 0; i -= 1) {
    const a = oldMid[i]!;
    const rowOff = i * cols;
    const nextRowOff = (i + 1) * cols;
    for (let j = n - 1; j >= 0; j -= 1) {
      if (a === newMid[j]!) {
        dp[rowOff + j] = dp[nextRowOff + j + 1]! + 1;
      } else {
        const down = dp[nextRowOff + j]!;
        const right = dp[rowOff + j + 1]!;
        dp[rowOff + j] = down >= right ? down : right;
      }
    }
  }
  const oldMatched = new Uint8Array(m);
  const newMatched = new Uint8Array(n);
  let i = 0;
  let j = 0;
  while (i < m && j < n) {
    if (oldMid[i]! === newMid[j]!) {
      oldMatched[i] = 1;
      newMatched[j] = 1;
      i += 1;
      j += 1;
    } else if (dp[(i + 1) * cols + j]! >= dp[i * cols + j + 1]!) {
      i += 1;
    } else {
      j += 1;
    }
  }
  return { oldMatched, newMatched };
}

/** 计算单对旧/新代码行的词级差异区段；超长或低相似度时返回 null 优雅退回整行高亮。 */
export function computeWordDiff(oldText: string, newText: string): WordDiffPair | null {
  if (oldText === newText) return null;
  if (oldText.length > MAX_WORD_DIFF_LINE_LEN || newText.length > MAX_WORD_DIFF_LINE_LEN) {
    return null;
  }
  const oldTokens = tokenizeWords(oldText);
  const newTokens = tokenizeWords(newText);
  const oldLen = oldTokens.length;
  const newLen = newTokens.length;

  let prefixLen = 0;
  const minLen = Math.min(oldLen, newLen);
  while (prefixLen < minLen && oldTokens[prefixLen]! === newTokens[prefixLen]!) {
    prefixLen += 1;
  }

  let suffixLen = 0;
  while (
    suffixLen < minLen - prefixLen &&
    oldTokens[oldLen - 1 - suffixLen]! === newTokens[newLen - 1 - suffixLen]!
  ) {
    suffixLen += 1;
  }

  const oldMid = oldTokens.slice(prefixLen, oldLen - suffixLen);
  const newMid = newTokens.slice(prefixLen, newLen - suffixLen);
  const lcs = computeLcsMatches(oldMid, newMid);

  const oldNonWsTotal = measureNonWsLen(oldTokens);
  const newNonWsTotal = measureNonWsLen(newTokens);
  const useNonWs = oldNonWsTotal > 0 || newNonWsTotal > 0;
  const denom = useNonWs
    ? Math.max(oldNonWsTotal, newNonWsTotal)
    : Math.max(oldText.length, newText.length);

  let commonLen = 0;
  const addCommon = (tok: string) => {
    if (!useNonWs || !isWhitespaceToken(tok)) commonLen += tok.length;
  };
  for (let i = 0; i < prefixLen; i += 1) addCommon(oldTokens[i]!);
  if (lcs) {
    for (let i = 0; i < oldMid.length; i += 1) {
      if (lcs.oldMatched[i]) addCommon(oldMid[i]!);
    }
  }
  for (let i = 0; i < suffixLen; i += 1) addCommon(oldTokens[oldLen - suffixLen + i]!);

  if (denom === 0 || commonLen / denom < MIN_SIMILARITY_RATIO) {
    return null;
  }

  const oldSegments: WordDiffSegment[] = [];
  const newSegments: WordDiffSegment[] = [];

  for (let i = 0; i < prefixLen; i += 1) {
    const tok = oldTokens[i]!;
    pushSegment(oldSegments, tok, false);
    pushSegment(newSegments, tok, false);
  }
  for (let i = 0; i < oldMid.length; i += 1) {
    pushSegment(oldSegments, oldMid[i]!, !(lcs?.oldMatched[i] ?? 0));
  }
  for (let i = 0; i < newMid.length; i += 1) {
    pushSegment(newSegments, newMid[i]!, !(lcs?.newMatched[i] ?? 0));
  }
  for (let i = 0; i < suffixLen; i += 1) {
    const tok = oldTokens[oldLen - suffixLen + i]!;
    pushSegment(oldSegments, tok, false);
    pushSegment(newSegments, tok, false);
  }

  return { oldSegments, newSegments };
}

/** 对单个文件块执行连续 del/add 配对，按需产出词级差异索引与 Side-by-Side 行序列。 */
export function buildBlockDiffModel(
  lines: readonly ParsedDiffLine[],
  blockKey: string,
  includeSideBySide = true,
): BlockDiffModel {
  const wordDiffByIndex = new Map<number, WordDiffSegment[]>();
  const sideBySideRows: SideBySideRow[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i]!;
    if (line.kind === "hunk" || line.kind === "meta") {
      if (includeSideBySide) sideBySideRows.push({ kind: "span", key: `${blockKey}:s:${i}`, line });
      i += 1;
      continue;
    }
    if (line.kind === "ctx") {
      if (includeSideBySide) {
        sideBySideRows.push({
          kind: "pair",
          key: `${blockKey}:c:${i}`,
          left: line,
          right: line,
          leftIdx: i,
          rightIdx: i,
          wordDiff: null,
        });
      }
      i += 1;
      continue;
    }
    if (line.kind === "del") {
      const delStart = i;
      while (i < lines.length && lines[i]!.kind === "del") i += 1;
      const delEnd = i;
      const addStart = i;
      while (i < lines.length && lines[i]!.kind === "add") i += 1;
      const addEnd = i;

      const delCount = delEnd - delStart;
      const addCount = addEnd - addStart;
      const pairCount = Math.max(delCount, addCount);
      const allowWordDiff =
        addCount > 0 && delCount <= MAX_BLOCK_PAIR_LINES && addCount <= MAX_BLOCK_PAIR_LINES;

      for (let k = 0; k < pairCount; k += 1) {
        const leftIdx = k < delCount ? delStart + k : null;
        const rightIdx = k < addCount ? addStart + k : null;
        const left = leftIdx !== null ? lines[leftIdx]! : null;
        const right = rightIdx !== null ? lines[rightIdx]! : null;
        let wordDiff: WordDiffPair | null = null;
        if (left && right && allowWordDiff) {
          const oldContent = splitDiffLinePrefix(left).content;
          const newContent = splitDiffLinePrefix(right).content;
          wordDiff = computeWordDiff(oldContent, newContent);
          if (wordDiff) {
            wordDiffByIndex.set(leftIdx!, wordDiff.oldSegments);
            wordDiffByIndex.set(rightIdx!, wordDiff.newSegments);
          }
        }
        if (includeSideBySide) {
          sideBySideRows.push({
            kind: "pair",
            key: `${blockKey}:p:${delStart}:${k}`,
            left,
            right,
            leftIdx,
            rightIdx,
            wordDiff,
          });
        }
      }
      continue;
    }
    // 独立的 add 行（前无连续 del 块）
    if (includeSideBySide) {
      sideBySideRows.push({
        kind: "pair",
        key: `${blockKey}:a:${i}`,
        left: null,
        right: line,
        leftIdx: null,
        rightIdx: i,
        wordDiff: null,
      });
    }
    i += 1;
  }

  return { wordDiffByIndex, sideBySideRows };
}
