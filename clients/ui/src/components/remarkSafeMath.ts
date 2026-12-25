// 面向代码对话的 Markdown/数学公式边界治理（按 4 层第一性原理分层处理）：
// 1. L0 围栏代码块状态机扫描：遵循 CommonMark 行首多反引号/波浪线围栏规则（支持 CRLF、4+ 反引号嵌套与行内多反引号）；
// 2. L0 模型控制令牌净化：在非围栏正文中剥离 OpenAI/Codex 私有区引用令牌（`\uE200cite\uE202...\uE201`），
//    并保留 `\uE200entity\uE202[...]\uE201` 人类可读名；
// 3. L1 定界符规范化：保留引用块/列表缩进前缀将 `\[...\]` 与单行 `$$...$$` 升级为块级公式，
//    并将合法 `\(...\)`（含跨行与邻接 `$` 保护）规范化为行内显式 `$$...$$`，不合法内容原样保留；
// 4. L2 AST 安全校验：区分显式公式与单 `$`，防 Shell `$$`、代码模板 `${var}`、金额区间与裸中文散文误触发 KaTeX。

interface MdastPosition {
  start?: { offset?: number };
  end?: { offset?: number };
}

interface MdastNode {
  type: string;
  value?: string;
  position?: MdastPosition;
  children?: MdastNode[];
}

const CJK_RE = /[\u4e00-\u9fff]/;
const LATEX_CMD_RE = /\\[A-Za-z]+/;
const TEMPLATE_VAR_RE = /^\{[A-Za-z_][A-Za-z0-9_.]*\}/;
const CURRENCY_RANGE_RE = /^\d[\d,.]*(?:\s*(?:USD|RMB|CNY)|[-+/,–—])$/i;
const INLINE_BRACKET_CITATION_RE = /^\d+(?:[.,\s\-–—]+\d+)*$/;
const DOLLAR_FENCE_LINE_RE = /^[ \t]*(?:>[ \t]*)*\$\$[ \t]*\r?$/;
const STANDALONE_PREFIX_RE = /^[ \t]*(?:>[ \t]*)*$/;
const STANDALONE_LIST_PREFIX_RE = /^[ \t]*(?:[-*+]|\d+[.)])[ \t]+$/;
const TRAILING_HSPACE_RE = /^[ \t]*\r?$/;
const ENTITY_PUA_RE = /\uE200entity\uE202([^\uE201]*)\uE201/g;
const COMPLETE_PUA_RE = /\uE200[^\uE201]*\uE201/g;
// 仅裁剪行尾未闭合的合法控制令牌前缀（如流式吐出的 `\uE200cite\uE202turn1`），避免孤立 `\uE200` 误吞整段正文。
const TRAILING_PUA_RE = /\uE200(?:[a-z_]+(?:\uE202[^\uE201\r\n]*)?)?$/;
const STRAY_PUA_RE = /[\uE200-\uE202]/g;

/** 统计位置 `pos` 之前紧邻的连续反斜杠数量（偶数说明 `pos` 处的字符未被前导 `\` 转义）。 */
export function countPrecedingBackslashes(text: string, pos: number): number {
  let count = 0;
  for (let i = pos - 1; i >= 0 && text.charCodeAt(i) === 92; i -= 1) count += 1;
  return count;
}

/**
 * CommonMark 行内代码反引号单源扫描器：从 `start` 处的反引号起扫描等长闭合反引号。
 * 返回起始反引号串长度 `ticks` 与闭合后的下一索引 `closeEnd`（未闭合时为 `-1`）。
 */
export function scanInlineCodeSpan(
  text: string,
  start: number,
): { ticks: number; closeEnd: number } {
  const len = text.length;
  let ticks = 1;
  while (start + ticks < len && text.charCodeAt(start + ticks) === 96) ticks += 1;
  const opener = "`".repeat(ticks);
  let close = text.indexOf(opener, start + ticks);
  while (close !== -1) {
    const prevTick = close > 0 && text.charCodeAt(close - 1) === 96;
    const nextTick = close + ticks < len && text.charCodeAt(close + ticks) === 96;
    if (!prevTick && !nextTick) return { ticks, closeEnd: close + ticks };
    close = text.indexOf(opener, close + 1);
  }
  return { ticks, closeEnd: -1 };
}

/** 剥离模型协议层的 Unicode 私有区引用/实体控制令牌（在行内代码切分前运行，避免令牌内反引号切裂）。 */
function stripModelControlTokens(text: string): string {
  if (!text.includes("\uE200") && !text.includes("\uE201") && !text.includes("\uE202")) {
    return text;
  }
  return text
    .replace(ENTITY_PUA_RE, (_m, payload: string) => {
      try {
        const parsed: unknown = JSON.parse(payload);
        if (Array.isArray(parsed) && typeof parsed[1] === "string") return parsed[1];
      } catch {
        // 非标准 entity 载荷直接剥离
      }
      return "";
    })
    .replace(COMPLETE_PUA_RE, "")
    .replace(TRAILING_PUA_RE, "")
    .replace(STRAY_PUA_RE, "");
}

/** 去除多行块公式内部可能携带的引用块 `> ` 前缀与 CRLF `\r`，并按外层容器前缀重建块级 `$$`。 */
function formatDisplayBlock(prefix: string, rawExpr: string): string {
  const normalizedExpr = rawExpr.replace(/\r/g, "");
  const quoteLead = prefix.includes(">") ? prefix : "";
  const cleaned = quoteLead
    ? normalizedExpr
        .split("\n")
        .map((line) => line.replace(/^[ \t]*(?:>[ \t]?)+/, ""))
        .join("\n")
        .trim()
    : normalizedExpr.trim();
  const body = prefix
    ? cleaned
        .split("\n")
        .map((line) => `${prefix}${line}`)
        .join("\n")
    : cleaned;
  return `${prefix}$$\n${body}\n${prefix}$$`;
}

function findClosingDollarFence(text: string, afterOpenLine: number): number {
  let pos = afterOpenLine;
  while (pos < text.length) {
    const nl = text.indexOf("\n", pos);
    const lineEnd = nl === -1 ? text.length : nl;
    if (DOLLAR_FENCE_LINE_RE.test(text.slice(pos, lineEnd))) return lineEnd;
    if (nl === -1) break;
    pos = nl + 1;
  }
  return -1;
}

function findInlineDoubleDollarClose(text: string, from: number, lineEnd: number): number {
  for (let k = from; k + 1 < lineEnd; k += 1) {
    const ch = text.charCodeAt(k);
    if (ch === 96) return -1;
    if (ch === 36) {
      if (countPrecedingBackslashes(text, k) % 2 !== 0) continue;
      let run = 1;
      while (k + run < lineEnd && text.charCodeAt(k + run) === 36) run += 1;
      if (run === 2) return k;
      // 跳过整段 1 个或 3+ 个连续 `$`，绝不将 `$$$` 劈成 `$` + `$$`。
      k += run - 1;
    }
  }
  return -1;
}

/** 对非行内代码且非已闭合 `$$...$$` 片段执行数学定界符规范化（独占一行的单行 `$$...$$` 同步升格为块级公式）。 */
function transformOutsideInlineCode(text: string, fn: (plain: string) => string): string {
  let out = "";
  let plainStart = 0;
  let i = 0;
  while (i < text.length) {
    if (text.charCodeAt(i) === 96) {
      const { ticks, closeEnd } = scanInlineCodeSpan(text, i);
      if (closeEnd !== -1) {
        if (i > plainStart) out += fn(text.slice(plainStart, i));
        out += text.slice(i, closeEnd);
        i = closeEnd;
        plainStart = i;
        continue;
      }
      i += ticks;
      continue;
    }

    if (text.charCodeAt(i) === 36 && countPrecedingBackslashes(text, i) % 2 === 0) {
      let run = 1;
      while (i + run < text.length && text.charCodeAt(i + run) === 36) run += 1;
      if (run !== 2) {
        // 整段跳过单 `$` 或 `$$$` 及以上连续 `$`，避免把 `$$$` 切裂为 `$` + `$$`。
        i += run;
        continue;
      }
      const lineStart = text.lastIndexOf("\n", i - 1) + 1;
      const nl = text.indexOf("\n", i + 2);
      const lineEnd = nl === -1 ? text.length : nl;
      const contentEnd =
        lineEnd > lineStart && text.charCodeAt(lineEnd - 1) === 13 ? lineEnd - 1 : lineEnd;
      const beforeOnLine = text.slice(lineStart, i);
      const restOnLine = text.slice(i + 2, lineEnd);

      // 1. 已闭合的多行 `$$ ... $$` 块级公式：整段原样保留，绝不进入 `\[`/`\(` 扫描。
      if (
        lineStart >= plainStart &&
        STANDALONE_PREFIX_RE.test(beforeOnLine) &&
        TRAILING_HSPACE_RE.test(restOnLine) &&
        nl !== -1
      ) {
        const closeLineEnd = findClosingDollarFence(text, nl + 1);
        if (closeLineEnd !== -1) {
          if (lineStart > plainStart) out += fn(text.slice(plainStart, lineStart));
          out += text.slice(lineStart, closeLineEnd);
          i = closeLineEnd;
          plainStart = i;
          continue;
        }
      }

      // 2. 已闭合的单行 `$$...$$`：跳过内部扫描；若独占一行则保留容器前缀升格为块级公式。
      const close = findInlineDoubleDollarClose(text, i + 2, contentEnd);
      if (close !== -1) {
        const expr = text.slice(i + 2, close);
        const trimmed = expr.trim();
        if (trimmed && !isLikelyProseOrCode(trimmed, true)) {
          const afterClose = text.slice(close + 2, lineEnd);
          if (lineStart >= plainStart && TRAILING_HSPACE_RE.test(afterClose)) {
            if (STANDALONE_PREFIX_RE.test(beforeOnLine)) {
              if (lineStart > plainStart) out += fn(text.slice(plainStart, lineStart));
              out += formatDisplayBlock(beforeOnLine, expr);
              i = lineEnd;
              plainStart = i;
              continue;
            }
            if (STANDALONE_LIST_PREFIX_RE.test(beforeOnLine)) {
              if (lineStart > plainStart) out += fn(text.slice(plainStart, lineStart));
              out += `${beforeOnLine}\n${formatDisplayBlock(" ".repeat(beforeOnLine.length), expr)}`;
              i = lineEnd;
              plainStart = i;
              continue;
            }
          }
          if (i > plainStart) out += fn(text.slice(plainStart, i));
          out += text.slice(i, close + 2);
          i = close + 2;
          plainStart = i;
          continue;
        }
      }
      i += 2;
      continue;
    }

    i += 1;
  }
  if (plainStart < text.length) out += fn(text.slice(plainStart));
  return out;
}

function findMatchingEscapedClose(
  chunk: string,
  from: number,
  openCode: number,
  closeCode: number,
): number {
  for (let j = from; j + 1 < chunk.length; j += 1) {
    if (chunk.charCodeAt(j) !== 92 || countPrecedingBackslashes(chunk, j) % 2 !== 0) continue;
    const next = chunk.charCodeAt(j + 1);
    if (next === closeCode) return j;
    if (next === openCode) return -1;
  }
  return -1;
}

function normalizeMathChunk(chunk: string): string {
  if (!chunk.includes("\\[") && !chunk.includes("\\(")) return chunk;
  let out = "";
  let cursor = 0;
  let i = 0;

  while (i + 1 < chunk.length) {
    if (chunk.charCodeAt(i) !== 92 || countPrecedingBackslashes(chunk, i) % 2 !== 0) {
      i += 1;
      continue;
    }
    const delim = chunk.charCodeAt(i + 1);

    // 1. 转换偶反斜杠起止的 `\[...\]`（排除 `\\[6pt]`，行内过滤数字引用 `\[1\]`、非法公式与裸中文散文）。
    if (delim === 91) {
      const closeIdx = findMatchingEscapedClose(chunk, i + 2, 91, 93);
      if (closeIdx !== -1) {
        const rawExpr = chunk.slice(i + 2, closeIdx);
        const lineStart = chunk.lastIndexOf("\n", i - 1) + 1;
        const nl = chunk.indexOf("\n", closeIdx + 2);
        const lineEnd = nl === -1 ? chunk.length : nl;
        const beforeOnLine = chunk.slice(lineStart, i);
        const afterOnLine = chunk.slice(closeIdx + 2, lineEnd);

        if (
          lineStart >= cursor &&
          STANDALONE_PREFIX_RE.test(beforeOnLine) &&
          TRAILING_HSPACE_RE.test(afterOnLine)
        ) {
          out += chunk.slice(cursor, lineStart) + formatDisplayBlock(beforeOnLine, rawExpr);
          i = lineEnd;
          cursor = lineEnd;
          continue;
        }

        const trimmed = rawExpr.replace(/\r/g, "").trim();
        const collapsed = trimmed.replace(/\s*\n\s*/g, " ");
        if (
          !collapsed ||
          INLINE_BRACKET_CITATION_RE.test(collapsed) ||
          isLikelyProseOrCode(collapsed, false) ||
          !isValidInlineLatex(collapsed)
        ) {
          i = closeIdx + 2;
          continue;
        }
        const quotePrefix = beforeOnLine.match(/^[ \t]*(?:>[ \t]*)+/)?.[0] ?? "";
        if (quotePrefix) {
          const display = formatDisplayBlock(quotePrefix, rawExpr);
          if (TRAILING_HSPACE_RE.test(afterOnLine)) {
            out += `${chunk.slice(cursor, i)}\n${display}`;
            i = lineEnd;
            cursor = lineEnd;
          } else {
            out += `${chunk.slice(cursor, i)}\n${display}\n${quotePrefix}`;
            i = closeIdx + 2;
            cursor = i;
          }
          continue;
        }
        out += `${chunk.slice(cursor, i)}\n$$\n${trimmed}\n$$\n`;
        i = closeIdx + 2;
        cursor = i;
        continue;
      }
      i += 2;
      continue;
    }

    // 2. 转换偶反斜杠起止的 `\(...\)` 为行内显式 `$$...$$`；非法内容（如 `\(a % b\)`）直接跳过以原样回吐原文。
    if (delim === 40) {
      const closeIdx = findMatchingEscapedClose(chunk, i + 2, 40, 41);
      if (closeIdx !== -1) {
        const inner = chunk
          .slice(i + 2, closeIdx)
          .replace(/\r/g, "")
          .trim()
          .replace(/\s*\n\s*/g, " ");
        if (
          !inner ||
          inner.includes("$$") ||
          isLikelyProseOrCode(inner, true) ||
          !isValidInlineLatex(inner)
        ) {
          i = closeIdx + 2;
          continue;
        }
        const prefixSlice = chunk.slice(cursor, i);
        const before = prefixSlice ? prefixSlice.at(-1) : out.at(-1);
        const after = closeIdx + 2 < chunk.length ? chunk[closeIdx + 2] : "";
        const padL = before === "$" ? " " : "";
        const padR = after === "$" ? " " : "";
        out += `${prefixSlice}${padL}$$${inner}$$${padR}`;
        i = closeIdx + 2;
        cursor = i;
        continue;
      }
      i += 2;
      continue;
    }

    i += 1;
  }

  if (cursor === 0) return chunk;
  return out + chunk.slice(cursor);
}

/**
 * 预处理非代码块正文（CommonMark 行首围栏状态机 + 行内多反引号安全扫描，完整兼容 CRLF）：
 * - 净化模型私有引用控制令牌；
 * - 规范化 `\[...\]`、单行 `$$...$$` 与 `\(...\)`。
 */
export function normalizeMathDelimiters(markdown: string): string {
  const needsPua =
    markdown.includes("\uE200") || markdown.includes("\uE201") || markdown.includes("\uE202");
  const needsMath = markdown.includes("\\(") || markdown.includes("\\[") || markdown.includes("$$");
  if (!needsPua && !needsMath) return markdown;

  const lines = markdown.split("\n");
  const out: string[] = [];
  let plainBuf: string[] = [];
  let fenceCloseRe: RegExp | null = null;

  const flushPlain = () => {
    if (plainBuf.length === 0) return;
    let block = plainBuf.join("\n");
    plainBuf = [];
    if (needsPua) block = stripModelControlTokens(block);
    if (needsMath) block = transformOutsideInlineCode(block, normalizeMathChunk);
    out.push(block);
  };

  for (const line of lines) {
    const clean = line.replace(/\r$/, "");
    if (!fenceCloseRe) {
      const closeRe = matchFenceOpen(clean);
      if (closeRe) {
        flushPlain();
        fenceCloseRe = closeRe;
        out.push(line);
        continue;
      }
      plainBuf.push(line);
    } else {
      out.push(line);
      if (fenceCloseRe.test(clean)) {
        fenceCloseRe = null;
      }
    }
  }
  flushPlain();
  return out.join("\n");
}

/** 识别 CommonMark 围栏代码块起始行（兼容引用块前缀与 Windows CRLF），命中返回对应闭合正则。 */
export function matchFenceOpen(line: string): RegExp | null {
  const clean = line.replace(/\r$/, "");
  const open = clean.match(/^[ \t]*(?:>[ \t]*)*(`{3,}|~{3,})/);
  if (!open?.[1]) return null;
  const marker = open[1];
  const rest = clean.slice(open[0].length);
  // Backtick 围栏 info string 不能包含反引号（避免把行首 ```` ```code``` ```` 误判为围栏）。
  if (marker[0] !== "~" && rest.includes("`")) return null;
  const ch = marker[0] ?? "`";
  return new RegExp(`^[ \\t]*(?:>[ \\t]*)*${ch}{${marker.length},}[ \\t]*\\r?$`);
}

function isExplicitDoubleDollar(node: MdastNode, expr: string): boolean {
  const start = node.position?.start?.offset;
  const end = node.position?.end?.offset;
  return typeof start === "number" && typeof end === "number" && end - start >= expr.length + 4;
}

function isLikelyProseOrCode(expr: string, explicit: boolean): boolean {
  if (!expr || expr.startsWith(" ") || expr.endsWith(" ")) return true;
  if (expr.includes("`") || expr.includes("\n") || expr.includes("\r")) return true;
  // 无论单 `$` 还是双 `$$`（如 Shell 变量 `PID 是 $$，子进程是 $$`），只要出现裸中文且无任何 LaTeX 命令就视为散文误配对。
  if (CJK_RE.test(expr) && !LATEX_CMD_RE.test(expr)) return true;
  if (explicit) return false;
  if (TEMPLATE_VAR_RE.test(expr)) return true;
  if (CURRENCY_RANGE_RE.test(expr.trim())) return true;
  return false;
}

const LATEX_VALID_CACHE = new Map<string, boolean>();
const LATEX_CACHE_LIMIT = 512;

/**
 * 轻量词法/结构校验：替代同步 `katex.renderToString`，消除流式半截公式异常风暴与合法公式双遍渲染。
 * 校验项：括号 `{}` 配对、无末尾悬挂反斜杠、无裸露未转义 `%` / 独立 `&`、无未花括号包裹的双下标/上标。
 */
function passesLightweightLatexCheck(expr: string): boolean {
  let braceDepth = 0;
  let envDepth = 0;
  for (let i = 0; i < expr.length; i += 1) {
    const ch = expr.charCodeAt(i);
    if (ch === 92) {
      // 末尾悬挂反斜杠（流式未闭合控制序列）
      if (i + 1 >= expr.length) return false;
      if (expr.startsWith("\\begin{", i)) envDepth += 1;
      else if (expr.startsWith("\\end{", i)) {
        envDepth -= 1;
        if (envDepth < 0) return false;
      }
      i += 1;
      continue;
    }
    if (ch === 123) braceDepth += 1;
    else if (ch === 125) {
      braceDepth -= 1;
      if (braceDepth < 0) return false;
    } else if (ch === 37) {
      // 未转义 `%` 在 LaTeX 中会注释掉后续内容
      return false;
    } else if (ch === 38 && envDepth === 0) {
      // 非 `\begin{...}` 环境内的裸 `&` 会触发 KaTeX 对齐报错
      return false;
    } else if ((ch === 95 || ch === 94) && i + 1 < expr.length) {
      const next = expr.charCodeAt(i + 1);
      if (next === ch) return false;
    }
  }
  return braceDepth === 0 && envDepth === 0;
}

function isValidInlineLatex(expr: string): boolean {
  const cached = LATEX_VALID_CACHE.get(expr);
  if (cached !== undefined) return cached;
  const valid = passesLightweightLatexCheck(expr);
  if (LATEX_VALID_CACHE.size >= LATEX_CACHE_LIMIT) {
    const oldest = LATEX_VALID_CACHE.keys().next().value;
    if (oldest !== undefined) LATEX_VALID_CACHE.delete(oldest);
  }
  LATEX_VALID_CACHE.set(expr, valid);
  return valid;
}

function visit(node: MdastNode) {
  if (!node.children) return;
  for (let i = 0; i < node.children.length; i += 1) {
    const child = node.children[i];
    if (!child) continue;
    if (child.type === "inlineMath") {
      const expr = child.value ?? "";
      const explicit = isExplicitDoubleDollar(child, expr);
      if (isLikelyProseOrCode(expr, explicit) || !isValidInlineLatex(expr)) {
        const delim = explicit ? "$$" : "$";
        node.children[i] = { type: "text", value: `${delim}${expr}${delim}` };
        continue;
      }
    }
    visit(child);
  }
}

/** remark 插件（置于 remarkMath 之后）：还原非合法行内公式，保留显式公式并杜绝代码/金额/Shell 变量误触发。 */
export function remarkSafeMath() {
  return (tree: MdastNode) => {
    visit(tree);
  };
}
