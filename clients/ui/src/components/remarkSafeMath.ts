// 面向代码对话的 Markdown/数学公式边界治理（按 4 层第一性原理分层处理）：
// 1. L0 围栏代码块状态机扫描：遵循 CommonMark 行首多反引号/波浪线围栏规则（支持 4+ 反引号嵌套示例与行内多反引号）；
// 2. L0 模型控制令牌净化：在非围栏正文中剥离 OpenAI/Codex 私有区引用令牌（`\uE200cite\uE202...\uE201`），
//    并保留 `\uE200entity\uE202[...]\uE201` 人类可读名；
// 3. L1 定界符规范化：保留引用块/列表缩进前缀将 `\[...\]` 与单行 `$$...$$` 升级为块级公式，
//    并将 `\(...\)`（含跨行与邻接 `$` 保护）规范化为行内显式 `$$...$$`；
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
const ENTITY_PUA_RE = /\uE200entity\uE202([^\uE201]*)\uE201/g;
const COMPLETE_PUA_RE = /\uE200[^\uE201]*\uE201/g;
// 仅裁剪行尾未闭合的合法控制令牌前缀（如流式吐出的 `\uE200cite\uE202turn1`），避免孤立 `\uE200` 误吞整段正文。
const TRAILING_PUA_RE = /\uE200(?:[a-z_]+(?:\uE202[^\uE201\n]*)?)?$/;
const STRAY_PUA_RE = /[\uE200-\uE202]/g;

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

/** 对非行内代码片段执行数学定界符规范化（保留行内多反引号代码如 `` ` `` 不被改写）。 */
function transformOutsideInlineCode(text: string, fn: (plain: string) => string): string {
  let out = "";
  let plainStart = 0;
  let i = 0;
  while (i < text.length) {
    if (text[i] === "`") {
      let ticks = 0;
      while (i + ticks < text.length && text[i + ticks] === "`") ticks += 1;
      const opener = "`".repeat(ticks);
      let close = text.indexOf(opener, i + ticks);
      while (close !== -1) {
        const prevTick = close > 0 && text[close - 1] === "`";
        const nextTick = close + ticks < text.length && text[close + ticks] === "`";
        if (!prevTick && !nextTick) break;
        close = text.indexOf(opener, close + 1);
      }
      if (close !== -1) {
        if (i > plainStart) out += fn(text.slice(plainStart, i));
        out += text.slice(i, close + ticks);
        i = close + ticks;
        plainStart = i;
        continue;
      }
      i += ticks;
      continue;
    }
    i += 1;
  }
  if (plainStart < text.length) out += fn(text.slice(plainStart));
  return out;
}

/** 去除多行块公式内部可能携带的引用块 `> ` 前缀，并按外层容器前缀重建块级 `$$`。 */
function formatDisplayBlock(prefix: string, rawExpr: string): string {
  const quoteLead = prefix.includes(">") ? prefix : "";
  const cleaned = quoteLead
    ? rawExpr
        .split("\n")
        .map((line) => line.replace(/^[ \t]*(?:>[ \t]?)+/, ""))
        .join("\n")
        .trim()
    : rawExpr.trim();
  const body = prefix
    ? cleaned
        .split("\n")
        .map((line) => `${prefix}${line}`)
        .join("\n")
    : cleaned;
  return `${prefix}$$\n${body}\n${prefix}$$`;
}

function normalizeMathChunk(chunk: string): string {
  // 1. 保留行首容器前缀（引用 `> `、列表缩进）转换 `\[...\]` 块级公式，避免跨过提前闭合标记吞并同行多段公式。
  let next = chunk.replace(
    /(^|\n)([ \t]*(?:>[ \t]?)*[ \t]*)\\\[((?:(?!\\\]|\\\[)[\s\S])*?)\\\][ \t]*(?=\n|$)/g,
    (_m, nl: string, prefix: string, expr: string) => `${nl}${formatDisplayBlock(prefix, expr)}`,
  );
  // 2. 其余行内残留的 `\[...\]`（如与文字同行）。
  next = next.replace(/\\\[([\s\S]*?)\\\]/g, (_m, expr: string) => `\n$$\n${expr.trim()}\n$$\n`);
  // 3. 保留容器前缀（引用 `> `、列表项 `- ` / `1. ` 或缩进）将独占一行的单行 `$$...$$` 升格为块级公式。
  next = next.replace(
    /(^|\n)([ \t]*(?:>[ \t]?)*[ \t]*)\$\$((?:(?!\$\$)[^\n])+)\$\$[ \t]*(?=\n|$)/g,
    (_m, nl: string, prefix: string, expr: string) => `${nl}${formatDisplayBlock(prefix, expr)}`,
  );
  next = next.replace(
    /(^|\n)([ \t]*(?:[-*+]|\d+[.)])[ \t]+)\$\$((?:(?!\$\$)[^\n])+)\$\$[ \t]*(?=\n|$)/g,
    (_m, nl: string, listLead: string, expr: string) => {
      const indent = " ".repeat(listLead.length);
      return `${nl}${listLead}\n${formatDisplayBlock(indent, expr)}`;
    },
  );
  // 4. 将无歧义 `\(...\)`（支持跨行）规范化为行内 `$$...$$`；若紧邻 `$` 则补空分隔防 `$$$` 粘连。
  next = next.replace(
    /\\\(([\s\S]+?)\\\)/g,
    (match, expr: string, offset: number, full: string) => {
      const inner = expr.trim().replace(/\s*\n\s*/g, " ");
      if (!inner) return match;
      const before = offset > 0 ? full[offset - 1] : "";
      const after = offset + match.length < full.length ? full[offset + match.length] : "";
      const padL = before === "$" ? " " : "";
      const padR = after === "$" ? " " : "";
      return `${padL}$$${inner}$$${padR}`;
    },
  );
  return next;
}

/**
 * 预处理非代码块正文（CommonMark 行首围栏状态机 + 行内多反引号安全扫描）：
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
    if (!fenceCloseRe) {
      const closeRe = matchFenceOpen(line);
      if (closeRe) {
        flushPlain();
        fenceCloseRe = closeRe;
        out.push(line);
        continue;
      }
      plainBuf.push(line);
    } else {
      out.push(line);
      if (fenceCloseRe.test(line)) {
        fenceCloseRe = null;
      }
    }
  }
  flushPlain();
  return out.join("\n");
}

/** 识别 CommonMark 围栏代码块起始行（兼容引用块前缀），命中返回对应闭合正则。 */
export function matchFenceOpen(line: string): RegExp | null {
  const open = line.match(/^[ \t]*(?:>[ \t]?)*[ \t]*(`{3,}|~{3,})/);
  if (!open?.[1]) return null;
  const marker = open[1];
  const rest = line.slice(open[0].length);
  // Backtick 围栏 info string 不能包含反引号（避免把行首 ```` ```code``` ```` 误判为围栏）。
  if (marker[0] !== "~" && rest.includes("`")) return null;
  const ch = marker[0] ?? "`";
  return new RegExp(`^[ \\t]*(?:>[ \\t]?)*[ \\t]*${ch}{${marker.length},}[ \\t]*$`);
}

function isExplicitDoubleDollar(node: MdastNode, expr: string): boolean {
  const start = node.position?.start?.offset;
  const end = node.position?.end?.offset;
  return typeof start === "number" && typeof end === "number" && end - start >= expr.length + 4;
}

function isLikelyProseOrCode(expr: string, explicit: boolean): boolean {
  if (!expr || expr.startsWith(" ") || expr.endsWith(" ")) return true;
  if (expr.includes("`") || expr.includes("\n")) return true;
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
