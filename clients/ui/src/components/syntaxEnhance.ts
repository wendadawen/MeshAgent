// 语法高亮语义增强与多行拆分：在 highlight.js HAST 上补充 self/this、函数调用、类型/常量、具名参数与跨行彩虹括号，
// 并支持将整文件 HAST 无损按换行拆分为行级节点数组，供文件预览与 Markdown 代码块共用。

import {
  BRACKET_ONLY_LANGS,
  BUILTIN_TYPES,
  CODE_SEMANTIC_LANGS,
  CONTROL_WORDS,
  LANG_ALIAS_MAP,
  SELF_WORDS,
  SKIP_HLJS_CLASSES,
  THIS_SUPER_LANGS,
  THIS_SUPER_SET,
  TWO_SPACE_LANGS,
} from "./syntaxVocab";

export interface SyntaxText {
  type: "text";
  value: string;
}

export interface SyntaxElement {
  type: "element";
  tagName?: string;
  properties?: { className?: string[] };
  children?: SyntaxNode[];
}

export type SyntaxNode = SyntaxText | SyntaxElement | { type: string };

const PASCAL_TYPE_RE = /^[A-Z][A-Za-z0-9_]*[a-z][A-Za-z0-9_]*$/;
const UPPER_CONST_RE = /^[A-Z][A-Z0-9]*_[A-Z0-9_]+$/;
const TOKEN_RE = /[A-Za-z_][A-Za-z0-9_]*|->|=>|::|[()[\]{}<>]/g;
const BRACKET_RE = /[()[\]{}]/g;

type OpenBracket = "(" | "[" | "{";

interface EnhanceState {
  /** 彩虹括号嵌套栈，区分圆括号/方括号/花括号，避免把 `{ x = 1; }` 误染为具名调用参数。 */
  bracketStack: OpenBracket[];
  parenDepth: number;
  inParams: boolean;
  paramStarted: boolean;
  paramHadOuterParen: boolean;
  paramParenDepth: number;
  paramBracketDepth: number;
  genericDepth: number;
  paramAfterColon: boolean;
}

function makeSpan(cls: string, value: string): SyntaxElement {
  return {
    type: "element",
    tagName: "span",
    properties: { className: [cls] },
    children: [{ type: "text", value }],
  };
}

function getSelfSet(lang: string): ReadonlySet<string> | null {
  if (SELF_WORDS[lang]) return SELF_WORDS[lang];
  if (THIS_SUPER_LANGS.has(lang)) return THIS_SUPER_SET;
  return null;
}

function pushBracket(state: EnhanceState, ch: OpenBracket): string {
  const cls = `syn-brk-${state.bracketStack.length % 3}`;
  state.bracketStack.push(ch);
  if (ch === "(") state.parenDepth += 1;
  return cls;
}

function popBracket(state: EnhanceState, close: ")" | "]" | "}"): string {
  const expected: OpenBracket = close === ")" ? "(" : close === "]" ? "[" : "{";
  const last = state.bracketStack[state.bracketStack.length - 1];
  if (last === expected) {
    state.bracketStack.pop();
    if (expected === "(") state.parenDepth = Math.max(0, state.parenDepth - 1);
  } else if (state.bracketStack.length > 0) {
    const popped = state.bracketStack.pop();
    if (popped === "(") state.parenDepth = Math.max(0, state.parenDepth - 1);
  }
  return `syn-brk-${state.bracketStack.length % 3}`;
}

function isAtParamTop(state: EnhanceState): boolean {
  const baseParen = state.paramHadOuterParen ? 1 : 0;
  return (
    state.paramParenDepth === baseParen && state.paramBracketDepth === 0 && state.genericDepth === 0
  );
}

function enhanceBracketsOnly(text: string, state: EnhanceState): SyntaxNode[] {
  const out: SyntaxNode[] = [];
  let last = 0;
  BRACKET_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = BRACKET_RE.exec(text)) !== null) {
    if (m.index > last) out.push({ type: "text", value: text.slice(last, m.index) });
    const ch = m[0];
    if (ch === "(" || ch === "[" || ch === "{") {
      out.push(makeSpan(pushBracket(state, ch), ch));
    } else if (ch === ")" || ch === "]" || ch === "}") {
      out.push(makeSpan(popBracket(state, ch), ch));
    }
    last = m.index + ch.length;
  }
  if (last === 0) return [{ type: "text", value: text }];
  if (last < text.length) out.push({ type: "text", value: text.slice(last) });
  return out;
}

function nextNonSpace(text: string, from: number): { ch: string; second: string } {
  let i = from;
  while (i < text.length && (text[i] === " " || text[i] === "\t")) i += 1;
  return { ch: text[i] ?? "", second: text[i + 1] ?? "" };
}

function prevNonSpace(text: string, before: number): string {
  let i = before - 1;
  while (i >= 0 && (text[i] === " " || text[i] === "\t")) i -= 1;
  return i >= 0 ? (text[i] ?? "") : "";
}

function updateParamGap(gap: string, state: EnhanceState) {
  if (!state.inParams || !gap) return;
  for (let gi = 0; gi < gap.length; gi += 1) {
    const gch = gap[gi]!;
    if (!state.paramStarted && !/\s/.test(gch)) state.paramStarted = true;
    if (!isAtParamTop(state)) continue;
    if (gch === ",") {
      state.paramAfterColon = false;
    } else if (gch === ":" || gch === "=") {
      state.paramAfterColon = true;
    }
  }
}

function enhanceCodeText(
  text: string,
  state: EnhanceState,
  selfSet: ReadonlySet<string> | null,
  builtinTypes: ReadonlySet<string> | null,
): SyntaxNode[] {
  const out: SyntaxNode[] = [];
  let last = 0;
  TOKEN_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = TOKEN_RE.exec(text)) !== null) {
    const token = m[0];
    const start = m.index;
    const end = start + token.length;
    updateParamGap(text.slice(last, start), state);

    let cls: string | null = null;
    if (token === "(" || token === "[" || token === "{") {
      if (state.inParams && !state.paramStarted) {
        state.paramStarted = true;
        if (token === "(") state.paramHadOuterParen = true;
      }
      cls = pushBracket(state, token);
      if (state.inParams) {
        if (token === "(") state.paramParenDepth += 1;
        else state.paramBracketDepth += 1;
      }
    } else if (token === ")" || token === "]" || token === "}") {
      cls = popBracket(state, token);
      if (state.inParams) {
        if (token === ")") {
          state.paramParenDepth = Math.max(0, state.paramParenDepth - 1);
          if (state.paramParenDepth === 0) {
            state.paramAfterColon = false;
            state.genericDepth = 0;
          }
        } else {
          state.paramBracketDepth = Math.max(0, state.paramBracketDepth - 1);
        }
      }
    } else if (token === "<") {
      if (state.inParams) {
        if (!state.paramStarted) state.paramStarted = true;
        const prevCh = start > 0 ? (text[start - 1] ?? "") : "";
        const nextCh = text[end] ?? "";
        // 仅在紧贴泛型参数列表时增加泛型深度（允许 `<` 位于独立文本节点末尾、紧邻高亮类型 span），排除比较运算符 `a < b` / `<=` / `<<`。
        if (
          prevCh !== "<" &&
          prevCh !== " " &&
          prevCh !== "\t" &&
          nextCh !== "<" &&
          nextCh !== "=" &&
          nextCh !== " " &&
          nextCh !== "\t"
        ) {
          state.genericDepth += 1;
        }
      }
    } else if (token === ">") {
      if (state.inParams && state.genericDepth > 0) {
        state.genericDepth -= 1;
      }
    } else if (token === "->" || token === "=>" || token === "::") {
      if (state.inParams && !state.paramStarted) state.paramStarted = true;
      cls = "syn-op";
    } else {
      if (state.inParams && !state.paramStarted) state.paramStarted = true;
      const prevChar = start > 0 ? (text[start - 1] ?? "") : "";
      const immediateNext = text[end] ?? "";
      const next = nextNonSpace(text, end);
      const topBracket = state.bracketStack[state.bracketStack.length - 1];

      if (selfSet?.has(token) && prevChar !== ".") {
        cls = "syn-self";
      } else if (state.inParams && !state.paramAfterColon && isAtParamTop(state)) {
        if (!CONTROL_WORDS.has(token) && prevChar !== ".") cls = "syn-param";
      } else if (immediateNext === "(" && !CONTROL_WORDS.has(token)) {
        cls =
          PASCAL_TYPE_RE.test(token) || (builtinTypes?.has(token) && prevChar !== ".")
            ? "syn-type"
            : "syn-call";
      } else if (
        state.parenDepth > 0 &&
        topBracket === "(" &&
        prevChar !== "." &&
        next.ch === "=" &&
        next.second !== "=" &&
        prevNonSpace(text, start) !== "=" &&
        !CONTROL_WORDS.has(token) &&
        !UPPER_CONST_RE.test(token) &&
        !PASCAL_TYPE_RE.test(token)
      ) {
        cls = "syn-param";
      } else if (builtinTypes?.has(token) && prevChar !== ".") {
        cls = "syn-type";
      } else if (PASCAL_TYPE_RE.test(token)) {
        cls = "syn-type";
      } else if (UPPER_CONST_RE.test(token)) {
        cls = "syn-const";
      }
    }

    if (cls) {
      if (start > last) out.push({ type: "text", value: text.slice(last, start) });
      out.push(makeSpan(cls, token));
      last = end;
    }
  }

  if (last < text.length) updateParamGap(text.slice(last), state);
  if (last === 0) return [{ type: "text", value: text }];
  if (last < text.length) out.push({ type: "text", value: text.slice(last) });
  return out;
}

function walkChildren(
  nodes: SyntaxNode[],
  bracketsOnly: boolean,
  state: EnhanceState,
  selfSet: ReadonlySet<string> | null,
  builtinTypes: ReadonlySet<string> | null,
): SyntaxNode[] {
  const out: SyntaxNode[] = [];
  for (const node of nodes) {
    if (node.type === "text" && "value" in node) {
      const text = (node as SyntaxText).value;
      if (!text) continue;
      const expanded = bracketsOnly
        ? enhanceBracketsOnly(text, state)
        : enhanceCodeText(text, state, selfSet, builtinTypes);
      for (const part of expanded) out.push(part);
      continue;
    }
    if (node.type === "element" && "children" in node) {
      const el = node as SyntaxElement;
      const classes = el.properties?.className ?? [];
      if (classes.some((c) => SKIP_HLJS_CLASSES.has(c))) {
        if (state.inParams && !state.paramStarted) state.paramStarted = true;
        out.push(el);
        continue;
      }
      const enteringParams = classes.includes("hljs-params");
      const prevParams = enteringParams
        ? {
            inParams: state.inParams,
            paramStarted: state.paramStarted,
            paramHadOuterParen: state.paramHadOuterParen,
            paramParenDepth: state.paramParenDepth,
            paramBracketDepth: state.paramBracketDepth,
            genericDepth: state.genericDepth,
            paramAfterColon: state.paramAfterColon,
          }
        : null;
      if (enteringParams) {
        state.inParams = true;
        state.paramStarted = false;
        state.paramHadOuterParen = false;
        state.paramParenDepth = 0;
        state.paramBracketDepth = 0;
        state.genericDepth = 0;
        state.paramAfterColon = false;
      }
      const nextChildren = el.children
        ? walkChildren(el.children, bracketsOnly, state, selfSet, builtinTypes)
        : el.children;
      if (prevParams) {
        Object.assign(state, prevParams);
      }
      out.push({ ...el, children: nextChildren });
      continue;
    }
    out.push(node);
  }
  return out;
}

function normalizeLang(lang: string): string {
  const lower = lang.toLowerCase();
  return LANG_ALIAS_MAP[lower] ?? lower;
}

/** 对 highlight.js 生成的 HAST 子节点执行语义与括号对增强（纯函数，保留全部原有 hljs-* 类名）。 */
export function enhanceSyntaxNodes(nodes: SyntaxNode[], lang: string | null): SyntaxNode[] {
  if (!lang || nodes.length === 0) return nodes;
  const norm = normalizeLang(lang);
  const bracketsOnly = BRACKET_ONLY_LANGS.has(norm);
  if (!bracketsOnly && !CODE_SEMANTIC_LANGS.has(norm)) return nodes;
  const state: EnhanceState = {
    bracketStack: [],
    parenDepth: 0,
    inParams: false,
    paramStarted: false,
    paramHadOuterParen: false,
    paramParenDepth: 0,
    paramBracketDepth: 0,
    genericDepth: 0,
    paramAfterColon: false,
  };
  return walkChildren(
    nodes,
    bracketsOnly,
    state,
    bracketsOnly ? null : getSelfSet(norm),
    bracketsOnly ? null : (BUILTIN_TYPES[norm] ?? null),
  );
}

/** 供 Markdown 代码块挂载的 rehype 增强插件，复用与工作区源码预览完全一致的语义高亮规则。 */
export function rehypeEnhanceSyntax() {
  return (tree: SyntaxNode) => {
    const visit = (node: SyntaxNode) => {
      if (node.type !== "element" || !("children" in node)) return;
      const el = node as SyntaxElement;
      if (el.tagName === "code" && el.children) {
        const classes = el.properties?.className ?? [];
        if (classes.includes("no-highlight") || classes.includes("nohighlight")) return;
        const langCls = classes.find((c) => typeof c === "string" && c.startsWith("language-"));
        if (langCls) {
          el.children = enhanceSyntaxNodes(el.children, langCls.slice("language-".length));
          return;
        }
      }
      el.children?.forEach(visit);
    };
    if ("children" in tree && Array.isArray((tree as SyntaxElement).children)) {
      (tree as SyntaxElement).children!.forEach(visit);
    }
  };
}

/** 将整文件 HAST 节点数组按 `\n` 无损拆分为逐行数组，跨行注释/字符串自动延续外层高亮类名。 */
export function splitSyntaxNodesByLine(nodes: readonly SyntaxNode[]): SyntaxNode[][] {
  const lines: SyntaxNode[][] = [[]];

  const pushWrapped = (value: string, classStack: readonly string[]) => {
    if (!value) return;
    let cur: SyntaxNode = { type: "text", value };
    for (let i = classStack.length - 1; i >= 0; i -= 1) {
      cur = {
        type: "element",
        tagName: "span",
        properties: { className: [classStack[i]!] },
        children: [cur],
      };
    }
    lines[lines.length - 1]!.push(cur);
  };

  const visit = (list: readonly SyntaxNode[], classStack: string[]) => {
    for (const node of list) {
      if (node.type === "text" && "value" in node) {
        const text = (node as SyntaxText).value;
        if (!text.includes("\n")) {
          pushWrapped(text, classStack);
          continue;
        }
        const parts = text.split("\n");
        for (let i = 0; i < parts.length; i += 1) {
          if (i > 0) lines.push([]);
          pushWrapped(parts[i]!, classStack);
        }
      } else if (node.type === "element" && "children" in node) {
        const el = node as SyntaxElement;
        const cls = el.properties?.className?.join(" ") ?? "";
        if (cls) classStack.push(cls);
        if (el.children) visit(el.children, classStack);
        if (cls) classStack.pop();
      }
    }
  };

  visit(nodes, []);
  return lines;
}

/** 识别源码主缩进宽度（2 或 4 空格），供代码预览竖向缩进参考线使用。 */
export function detectIndentStep(lines: readonly string[], lang: string | null): 2 | 4 {
  let twoCount = 0;
  let fourCount = 0;
  const sampleLimit = Math.min(lines.length, 200);
  for (let i = 0; i < sampleLimit; i += 1) {
    const line = (lines[i] ?? "").replace(/\r$/, "");
    if (!line || line[0] !== " ") continue;
    let spaces = 0;
    while (spaces < line.length && line[spaces] === " ") spaces += 1;
    if (spaces >= line.length || line[spaces] === "*") continue;
    if (spaces === 2) twoCount += 1;
    else if (spaces === 4) fourCount += 1;
  }
  if (twoCount >= 2 && twoCount >= fourCount) return 2;
  if (fourCount >= 2) return 4;
  return lang && TWO_SPACE_LANGS.has(lang.toLowerCase()) ? 2 : 4;
}

/** 计算每一行的缩进层数（上限 8 层；块内空行自动承接相邻最小缩进，避免参考线断裂）。 */
export function computeLineIndents(lines: readonly string[], step: 2 | 4): Uint8Array {
  const n = lines.length;
  const levels = new Uint8Array(n);
  const blank = new Uint8Array(n);
  for (let i = 0; i < n; i += 1) {
    const line = (lines[i] ?? "").replace(/\r$/, "");
    let cols = 0;
    let pos = 0;
    while (pos < line.length) {
      const ch = line[pos];
      if (ch === " ") cols += 1;
      else if (ch === "\t") cols += step;
      else break;
      pos += 1;
    }
    if (pos === line.length) {
      blank[i] = 1;
    } else {
      levels[i] = Math.min(8, Math.floor(cols / step));
    }
  }
  let prev = 0;
  for (let i = 0; i < n; i += 1) {
    if (!blank[i]) prev = levels[i]!;
    else levels[i] = prev;
  }
  let next = 0;
  for (let i = n - 1; i >= 0; i -= 1) {
    if (!blank[i]) next = levels[i]!;
    else levels[i] = Math.min(levels[i]!, next);
  }
  return levels;
}
