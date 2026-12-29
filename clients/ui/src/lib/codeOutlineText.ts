// 零状态文本/脚本大纲与标识符提取纯工具（供 codeOutline 复用，单向无环）。

export type OutlineSymbolKind = "fn" | "class" | "type" | "const" | "heading" | "module";

export interface OutlineSymbol {
  name: string;
  kind: OutlineSymbolKind;
  line: number; // 1-based
  depth: number; // 0-2 缩进层级
  detail?: string;
}

export const MAX_SYMBOLS = 400;
export const MAX_LINE_SCAN_LEN = 4096;
const MAX_IDENT_LEN = 120;

export const CONTROL_KEYWORDS = new Set(
  "if else for while do switch case catch try finally return throw new delete sizeof decltype alignof typeof await yield super function class get set static async export import using typedef namespace operator assert".split(
    " ",
  ),
);

const clampDepth = (d: number): number => (d <= 0 ? 0 : d >= 2 ? 2 : 1);

export function addSym(
  out: OutlineSymbol[],
  name: string,
  kind: OutlineSymbolKind,
  line: number,
  depth: number,
  detail?: string,
  cap = MAX_SYMBOLS,
): void {
  if (out.length >= cap) return;
  out.push({ name, kind, line, depth: clampDepth(depth), ...(detail ? { detail } : {}) });
}

const MD_FENCE_RE = /^ {0,3}(`{3,}|~{3,})/;
const MD_HEADING_RE = /^ {0,3}(#{1,4})\s+(.+)$/;
const isWs = (ch: string): boolean => /\s/.test(ch);

/** 线性逆向剥离 Markdown 标题尾部空白与闭合 `#`（取代易回溯的 `/\s+#+\s*$/`）。 */
function stripClosingHashes(raw: string): string {
  let end = raw.length;
  while (end > 0 && isWs(raw[end - 1]!)) end -= 1;
  let hashStart = end;
  while (hashStart > 0 && raw[hashStart - 1] === "#") hashStart -= 1;
  if (hashStart < end && hashStart > 0 && isWs(raw[hashStart - 1]!)) {
    let wsStart = hashStart;
    while (wsStart > 0 && isWs(raw[wsStart - 1]!)) wsStart -= 1;
    return raw.slice(0, wsStart).trim();
  }
  return raw.slice(0, end).trim();
}

export function extractMarkdown(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  let fenceChar = "";
  let fenceLen = 0;
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const line = lines[i]!.slice(0, MAX_LINE_SCAN_LEN);
    const fm = MD_FENCE_RE.exec(line);
    if (fm) {
      const marker = fm[1]!;
      if (!fenceChar) {
        fenceChar = marker[0]!;
        fenceLen = marker.length;
      } else if (
        marker[0] === fenceChar &&
        marker.length >= fenceLen &&
        !line.slice(fm[0].length).trim()
      ) {
        fenceChar = "";
        fenceLen = 0;
      }
      continue;
    }
    if (fenceChar) continue;
    const hm = MD_HEADING_RE.exec(line);
    if (hm) {
      const level = hm[1]!.length;
      const text = stripClosingHashes(hm[2]!);
      if (text) addSym(out, text, "heading", i + 1, level - 1, `H${level}`);
    }
  }
  return out;
}

const MAKE_TARGET_RE = /^([A-Za-z0-9_./%-]+)\s*:(?![=:])/;
const SHELL_FN_RE =
  /^(?:function\s+([A-Za-z_][A-Za-z0-9_-]*)(?:\s*\(\s*\))?|([A-Za-z_][A-Za-z0-9_-]*)\s*\(\s*\))/;

export function extractMakefile(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const raw = lines[i]!.slice(0, MAX_LINE_SCAN_LEN);
    if (!raw || raw[0] === "\t" || raw.startsWith("#")) continue;
    const m = MAKE_TARGET_RE.exec(raw);
    if (m && m[1] !== ".PHONY" && !m[1]!.includes("$")) addSym(out, m[1]!, "module", i + 1, 0);
  }
  return out;
}

export function extractBash(lines: readonly string[], limit: number): OutlineSymbol[] {
  const out: OutlineSymbol[] = [];
  for (let i = 0; i < limit && out.length < MAX_SYMBOLS; i += 1) {
    const trimmed = lines[i]!.slice(0, MAX_LINE_SCAN_LEN).trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    const m = SHELL_FN_RE.exec(trimmed);
    const name = m?.[1] ?? m?.[2];
    if (name && !CONTROL_KEYWORDS.has(name)) addSym(out, name, "fn", i + 1, 0);
  }
  return out;
}

const IDENT_CHAR_RE = /[A-Za-z0-9_]/;
const VALID_IDENT_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;
const validateIdent = (raw: string): string | null =>
  raw.length >= 2 && raw.length <= MAX_IDENT_LEN && VALID_IDENT_RE.test(raw) ? raw : null;

/** 从双击/光标偏移位置提取合法编程标识符（拒绝纯数字、单字符与超长串）。 */
export function extractIdentifierAt(lineText: string, charOffset: number): string | null {
  if (!lineText || !Number.isFinite(charOffset)) return null;
  let anchor = Math.max(0, Math.min(lineText.length, Math.floor(charOffset)));
  if (anchor >= lineText.length || !IDENT_CHAR_RE.test(lineText[anchor]!)) {
    if (anchor > 0 && IDENT_CHAR_RE.test(lineText[anchor - 1]!)) anchor -= 1;
    else return null;
  }
  let start = anchor;
  let end = anchor + 1;
  while (start > 0 && IDENT_CHAR_RE.test(lineText[start - 1]!)) start -= 1;
  while (end < lineText.length && IDENT_CHAR_RE.test(lineText[end]!)) end += 1;
  return end - start > MAX_IDENT_LEN ? null : validateIdent(lineText.slice(start, end));
}

/** 从选中文本中提取合法编程标识符（拒绝纯数字、单字符、空白及超长串）。 */
export function extractIdentifierFromSelection(selectedText: string): string | null {
  return selectedText ? validateIdent(selectedText.trim()) : null;
}
