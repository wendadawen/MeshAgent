// Mermaid SVG 与内嵌 CSS 安全清洗：防 XSS、外部资源、样式逃逸、UI 覆盖欺骗、ID 碰撞与钓鱼链接。

import { parseSafeHttpUrl } from "../lib/format";

export const SVG_NS = "http://www.w3.org/2000/svg";
/** 单次清洗 SVG DOM 树允许遍历的最大节点数，防止超大/恶意 SVG 冻结主线程或 OOM。 */
export const MAX_SVG_SANITIZE_NODES = 20_000;
const MAX_CSS_NEST_DEPTH = 4;
const MAX_CSS_FIXPOINT_PASSES = 4;
const SVG_DROP_TAGS = new Set([
  "script",
  "foreignobject",
  "iframe",
  "object",
  "embed",
  "use",
  "image",
  "feimage",
  "animate",
  "animatemotion",
  "animatetransform",
  "discard",
  "set",
]);
const SAFE_MMD_ID_RE = /^mmd-[A-Za-z0-9_-]+$/;
const SAFE_FRAGMENT_HREF_RE = /^#[A-Za-z0-9_.:-]+$/;
const UNSAFE_HREF_CHAR_RE =
  /[\u0000-\u001f\u007f-\u009f\u061c\u200b-\u200f\u202a-\u202e\u2066-\u2069\ufeff]/;
const SAFE_CSS_PROP_RE = /^(?:--[A-Za-z0-9_-]+|-?[A-Za-z][A-Za-z0-9_-]*)$/;
const SAFE_LOCAL_URL_AT_RE =
  /^url\s*\(\s*(?:"#[A-Za-z0-9_.:-]+"|'#[A-Za-z0-9_.:-]+'|#[A-Za-z0-9_.:-]+)\s*\)/i;
const CSS_COMMENT_RE = /\/\*[\s\S]*?(?:\*\/|$)/g;
const CSS_FORBID_PROPS = new Set([
  "behavior",
  "-moz-binding",
  "binding",
  "src",
  "position",
  "z-index",
  "top",
  "right",
  "bottom",
  "left",
  "inset",
  "inset-block",
  "inset-block-start",
  "inset-block-end",
  "inset-inline",
  "inset-inline-start",
  "inset-inline-end",
  "all",
]);
const CSS_DANGEROUS_TOKEN_RE =
  /[{}\\]|[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]|@import|expression\s*\(|(?:-webkit-)?image-set\s*\(|(?:-moz-)?element\s*\(|:has\s*\(|(?:^|[^a-z0-9_-])(?:image|src)\s*\(|(?:javascript|vbscript|data)\s*:|(?:behavior|-moz-binding)\s*:|\/\*|\*\//i;
const CSS_NESTED_AT_RE = /^@(?:media|supports|layer)\b/i;

/** 校验 SVG 链接是否安全：仅 `<a>` 允许无内嵌凭证与控制/BiDi 字符的 `https://` URL，其余元素仅允许 `#fragment`。 */
export function isSafeSvgHref(raw: string, allowExternal = true): boolean {
  const trimmed = raw.trim();
  if (!trimmed || UNSAFE_HREF_CHAR_RE.test(trimmed)) return false;
  if (SAFE_FRAGMENT_HREF_RE.test(trimmed)) return true;
  if (!allowExternal || !/^https:\/\//i.test(trimmed)) return false;
  const parsed = parseSafeHttpUrl(trimmed);
  return parsed !== null && parsed.protocol === "https:";
}

function skipCssAtom(css: string, i: number): number {
  const ch = css[i];
  if (ch === "/" && css[i + 1] === "*") {
    const end = css.indexOf("*/", i + 2);
    return end === -1 ? css.length : end + 2;
  }
  if (ch === '"' || ch === "'") {
    let j = i + 1;
    while (j < css.length && css[j] !== ch) j += css[j] === "\\" ? 2 : 1;
    return Math.min(css.length, j + 1);
  }
  return i;
}

function stripCssComments(raw: string, replacement: string): string {
  let cur = raw;
  for (let i = 0; i < MAX_CSS_FIXPOINT_PASSES; i += 1) {
    const next = cur.replace(CSS_COMMENT_RE, replacement);
    if (next === cur) break;
    cur = next;
  }
  return cur.replace(/\/\*|\*\//g, replacement);
}

function hasUnsafeCssUrlIn(text: string): boolean {
  const re = /url\s*\(/gi;
  for (let m = re.exec(text); m !== null; m = re.exec(text)) {
    if (!SAFE_LOCAL_URL_AT_RE.test(text.slice(m.index))) return true;
  }
  return false;
}

function hasUnsafeCssUrl(raw: string): boolean {
  return (
    hasUnsafeCssUrlIn(stripCssComments(raw, " ")) || hasUnsafeCssUrlIn(stripCssComments(raw, ""))
  );
}

function hasDangerousCssText(raw: string): boolean {
  for (const text of [stripCssComments(raw, " "), stripCssComments(raw, "")]) {
    if (CSS_DANGEROUS_TOKEN_RE.test(text) || hasUnsafeCssUrlIn(text)) return true;
  }
  return false;
}

function splitCssTopLevel(raw: string, sep: "," | ";"): string[] {
  const out: string[] = [];
  let start = 0;
  let paren = 0;
  let bracket = 0;
  for (let i = 0; i < raw.length; i += 1) {
    const skipped = skipCssAtom(raw, i);
    if (skipped > i) {
      i = skipped - 1;
      continue;
    }
    const ch = raw[i];
    if (ch === "(") paren += 1;
    else if (ch === ")") paren = Math.max(0, paren - 1);
    else if (ch === "[") bracket += 1;
    else if (ch === "]") bracket = Math.max(0, bracket - 1);
    else if (ch === sep && paren === 0 && bracket === 0) {
      out.push(raw.slice(start, i));
      start = i + 1;
    }
  }
  out.push(raw.slice(start));
  return out;
}

function cleanSingleDeclaration(rawDecl: string): string | null {
  if (!rawDecl.trim() || hasDangerousCssText(rawDecl)) return null;
  const spaced = stripCssComments(rawDecl, " ").trim();
  const colon = spaced.indexOf(":");
  if (colon <= 0) return null;
  const prop = spaced.slice(0, colon).trim();
  const val = spaced.slice(colon + 1).trim();
  if (!val || !SAFE_CSS_PROP_RE.test(prop) || CSS_FORBID_PROPS.has(prop.toLowerCase())) return null;
  return `${prop}:${val}`;
}

/** 结构化声明清洗 + 不动点校验：整条丢弃含危险函数/协议/布局欺骗属性/外部 url() 的声明。 */
export function cleanCssDeclarations(decls: string): string {
  let cur = decls;
  for (let pass = 0; pass < MAX_CSS_FIXPOINT_PASSES; pass += 1) {
    const cleaned = splitCssTopLevel(cur, ";")
      .map(cleanSingleDeclaration)
      .filter((d): d is string => Boolean(d))
      .join(";");
    if (cleaned === cur) break;
    cur = cleaned;
  }
  return cur && !hasDangerousCssText(cur) ? cur : "";
}

/** 检测紧跟在 `#${scopeId}` 顶层复合选择器之后的兄弟组合器（`+`/`~`），防止样式溢出 SVG 兄弟节点。 */
function hasTopLevelSiblingCombinator(afterPrefix: string): boolean {
  let i = 0;
  let paren = 0;
  let bracket = 0;
  while (i < afterPrefix.length) {
    const skipped = skipCssAtom(afterPrefix, i);
    if (skipped > i) {
      i = skipped;
      continue;
    }
    const ch = afterPrefix[i]!;
    if (ch === "(") paren += 1;
    else if (ch === ")") paren = Math.max(0, paren - 1);
    else if (ch === "[") bracket += 1;
    else if (ch === "]") bracket = Math.max(0, bracket - 1);
    else if (paren === 0 && bracket === 0) {
      if (ch === "+" || ch === "~") return true;
      if (ch === ">") return false;
      if (/\s/.test(ch)) {
        while (i < afterPrefix.length && /\s/.test(afterPrefix[i]!)) i += 1;
        const next = afterPrefix[i];
        return next === "+" || next === "~";
      }
    }
    i += 1;
  }
  return false;
}

function scopeSingleSelector(sel: string, scopeId: string, origId?: string): string | null {
  if (!sel || sel.includes("@") || sel.includes("\\")) return null;
  const prefix = `#${scopeId}`;
  let normalized = sel;
  if (origId && origId !== scopeId) {
    const origPrefix = `#${origId}`;
    if (normalized.startsWith(origPrefix)) {
      const next = normalized[origPrefix.length];
      if (!next || /[\s.:#[>,+~]/.test(next)) {
        normalized = `${prefix}${normalized.slice(origPrefix.length)}`;
      }
    }
  }
  let scoped: string;
  if (normalized.startsWith(prefix)) {
    const next = normalized[prefix.length];
    scoped = !next || /[\s.:#[>,+~]/.test(next) ? normalized : `${prefix} ${normalized}`;
  } else if (/^svg(?=[\s.:#[>]|$)/i.test(normalized)) {
    scoped = normalized.replace(/^svg/i, prefix);
  } else {
    if (/^[+~]/.test(normalized)) return null;
    scoped = `${prefix} ${normalized}`;
  }
  if (hasTopLevelSiblingCombinator(scoped.slice(prefix.length))) return null;
  return scoped;
}

/** 清洗 SVG 内嵌 `<style>`：剔除危险 @ 规则、伪类逃逸、外部 url() 与变异载荷，并限制在 `#${scopeId}` 作用域内。 */
export function sanitizeSvgStyle(
  rawCss: string,
  scopeId: string,
  nestDepth = 0,
  origId?: string,
): string {
  const out: string[] = [];
  for (let i = 0, n = rawCss.length; i < n;) {
    while (i < n) {
      if (/\s/.test(rawCss[i]!)) i += 1;
      else if (rawCss[i] === "/" && rawCss[i + 1] === "*") i = skipCssAtom(rawCss, i);
      else break;
    }
    if (i >= n) break;
    const start = i;
    let brace = -1;
    while (i < n) {
      const skipped = skipCssAtom(rawCss, i);
      if (skipped > i) i = skipped;
      else if (rawCss[i] === "{") {
        brace = i;
        break;
      } else if (rawCss[i++] === ";") break;
    }
    if (brace === -1) continue;
    const headerRaw = rawCss.slice(start, brace);
    let depth = 1;
    for (i = brace + 1; i < n && depth > 0;) {
      const skipped = skipCssAtom(rawCss, i);
      if (skipped > i) i = skipped;
      else {
        if (rawCss[i] === "{") depth += 1;
        else if (rawCss[i] === "}") depth -= 1;
        i += 1;
      }
    }
    if (depth !== 0) continue;
    const bodyRaw = rawCss.slice(brace + 1, i - 1);
    const header = stripCssComments(headerRaw, " ").trim();
    const headerCollapsed = stripCssComments(headerRaw, "").trim();
    if (!header || hasDangerousCssText(headerRaw)) continue;
    if (header.startsWith("@") || headerCollapsed.startsWith("@")) {
      if (
        CSS_NESTED_AT_RE.test(header) &&
        CSS_NESTED_AT_RE.test(headerCollapsed) &&
        nestDepth < MAX_CSS_NEST_DEPTH
      ) {
        const inner = sanitizeSvgStyle(bodyRaw, scopeId, nestDepth + 1, origId);
        if (inner) out.push(`${header}{${inner}}`);
      }
      continue;
    }
    if (/[{}]/.test(stripCssComments(bodyRaw, " "))) continue;
    const scoped = splitCssTopLevel(header, ",")
      .map((s) => scopeSingleSelector(s.trim(), scopeId, origId))
      .filter((s): s is string => Boolean(s));
    if (scoped.length > 0) {
      const cleanedBody = cleanCssDeclarations(bodyRaw);
      if (cleanedBody) out.push(`${scoped.join(",")}{${cleanedBody}}`);
    }
  }
  return out.join("\n");
}

function removeSvgAttr(el: Element, attr: Attr) {
  if (attr.namespaceURI) el.removeAttributeNS(attr.namespaceURI, attr.localName);
  el.removeAttribute(attr.name);
}

let fallbackScopeSeq = 0;

function chooseSafeScopeId(rawId: string, preferredScopeId?: string): string {
  const isUniqueInDoc = (id: string) =>
    typeof document === "undefined" || document.getElementById(id) === null;
  if (SAFE_MMD_ID_RE.test(rawId) && isUniqueInDoc(rawId)) return rawId;
  if (preferredScopeId && SAFE_MMD_ID_RE.test(preferredScopeId)) return preferredScopeId;
  fallbackScopeSeq += 1;
  return `mmd-svg-${fallbackScopeSeq}`;
}

/** 清洗 SVG DOM 树并强制分配无冲突的 `mmd-` 根 ID 前缀；超出节点数上限时 fail-closed 清空并返回 false。 */
export function sanitizeSvgTree(root: Element, preferredScopeId?: string): boolean {
  const rawId = root.getAttribute("id")?.trim() ?? "";
  const scopeId = chooseSafeScopeId(rawId, preferredScopeId);
  if (rawId !== scopeId) root.setAttribute("id", scopeId);

  const rejectOversized = () => {
    root.replaceChildren();
    for (const attr of [...root.attributes]) {
      if (attr.name !== "id") removeSvgAttr(root, attr);
    }
    return false;
  };

  const doomed: Element[] = [];
  const stack: Element[] = [root];
  let visited = 0;
  while (stack.length > 0) {
    const el = stack.pop()!;
    visited += 1;
    if (visited > MAX_SVG_SANITIZE_NODES) return rejectOversized();
    if (el.namespaceURI !== SVG_NS) {
      doomed.push(el);
      continue;
    }
    const tag = (el.localName || el.tagName).toLowerCase();
    if (SVG_DROP_TAGS.has(tag)) {
      doomed.push(el);
      continue;
    }
    if (tag === "style") {
      const scoped = sanitizeSvgStyle(el.textContent ?? "", scopeId, 0, rawId || undefined);
      if (!scoped) doomed.push(el);
      else el.textContent = scoped;
    }
    for (const attr of [...el.attributes]) {
      const name = attr.name.toLowerCase();
      const local = attr.localName.toLowerCase();
      const compact = attr.value.replace(/[\u0000-\s]+/g, "");
      if (name.startsWith("on")) {
        removeSvgAttr(el, attr);
      } else if (name === "href" || name === "xlink:href" || local === "href") {
        if (!isSafeSvgHref(attr.value, tag === "a")) removeSvgAttr(el, attr);
      } else if (name === "style") {
        const cleaned = cleanCssDeclarations(attr.value);
        if (!cleaned) removeSvgAttr(el, attr);
        else if (cleaned !== attr.value) el.setAttribute(attr.name, cleaned);
      } else if ((tag === "a" && name === "target") || name === "xlink:show" || local === "show") {
        removeSvgAttr(el, attr);
      } else if (
        /^(?:javascript|vbscript|data):/i.test(compact) ||
        /(?:javascript|vbscript):/i.test(compact) ||
        hasUnsafeCssUrl(attr.value)
      ) {
        removeSvgAttr(el, attr);
      }
    }
    const children = el.children;
    if (visited + stack.length + children.length > MAX_SVG_SANITIZE_NODES) {
      return rejectOversized();
    }
    for (let i = children.length - 1; i >= 0; i -= 1) {
      stack.push(children[i]!);
    }
  }
  for (const el of doomed) el.remove();
  return true;
}
