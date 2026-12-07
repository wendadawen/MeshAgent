// 面向代码对话的数学公式边界治理：
// 1. 兼容非代码块内的 `\[...\]` / `\(...\)` 定界符；
// 2. 在 MDAST 层校验 `inlineMath` 节点，将代码模板 `${var}`、环境变量 `$HOME`、金额 `$10` 及非法 LaTeX
//    无损还原为普通文本，避免误染 KaTeX 报错红字，同时完整保留 `$O(n)$`、`$$...$$` 等真公式。

import katex from "katex";

interface MdastNode {
  type: string;
  value?: string;
  children?: MdastNode[];
}

const CJK_RE = /[\u4e00-\u9fff]/;
const TEMPLATE_VAR_RE = /^\{[A-Za-z_][A-Za-z0-9_.]*\}/;
const CURRENCY_RE = /^\d[\d,.\s]*(?:%|k|K|m|M|USD|RMB|CNY)?$/;

/** 将非代码块内的 `\[...\]` 与 `\(...\)` 规范化为 remark-math 识别的 `$$...$$` / `$...$`。 */
export function normalizeMathDelimiters(markdown: string): string {
  if (!markdown.includes("\\(") && !markdown.includes("\\[")) return markdown;
  const segments = markdown.split(/(```[\s\S]*?(?:```|$)|~~~[\s\S]*?(?:~~~|$)|`[^`\n]+`)/g);
  return segments
    .map((segment, index) => {
      if (index % 2 === 1) return segment;
      return segment
        .replace(/\\\[([\s\S]*?)\\\]/g, (_match, expr: string) => `\n$$\n${expr.trim()}\n$$\n`)
        .replace(/\\\((.+?)\\\)/g, (_match, expr: string) => `$${expr.trim()}$`);
    })
    .join("");
}

function isLikelyCodeOrCurrency(expr: string): boolean {
  if (!expr || expr.startsWith(" ") || expr.endsWith(" ")) return true;
  if (expr.includes("`") || expr.includes("\n")) return true;
  if (CJK_RE.test(expr)) return true;
  if (TEMPLATE_VAR_RE.test(expr)) return true;
  if (CURRENCY_RE.test(expr.trim())) return true;
  return false;
}

function isValidInlineLatex(expr: string): boolean {
  try {
    katex.renderToString(expr, {
      displayMode: false,
      throwOnError: true,
      strict: false,
    });
    return true;
  } catch {
    return false;
  }
}

function visit(node: MdastNode) {
  if (!node.children) return;
  for (let i = 0; i < node.children.length; i += 1) {
    const child = node.children[i];
    if (!child) continue;
    if (child.type === "inlineMath") {
      const expr = child.value ?? "";
      if (isLikelyCodeOrCurrency(expr) || !isValidInlineLatex(expr)) {
        node.children[i] = { type: "text", value: `$${expr}$` };
        continue;
      }
    }
    visit(child);
  }
}

/** remark 插件（置于 remarkMath 之后）：还原非合法行内公式，杜绝代码与金额误触发 KaTeX 红字。 */
export function remarkSafeMath() {
  return (tree: MdastNode) => {
    visit(tree);
  };
}
