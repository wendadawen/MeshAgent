// 静态工作区 SVG 安全净化（供 <img> data URL 使用）：
// 增加字节与节点上限防 DoS，保留安全同文档片段 `<use href="#id">`，并复用 Mermaid SVG 清洗原语。

import {
  SVG_NS,
  cleanCssDeclarations,
  isSafeSvgHref,
  sanitizeSvgStyle,
} from "../../components/mermaidSanitize";
import { base64ToBytes } from "../../lib/utils";

export const MAX_INLINE_SVG_BYTES = 2 * 1024 * 1024;
export const MAX_INLINE_SVG_NODES = 20_000;

const SAFE_FRAGMENT_HREF_RE = /^#[A-Za-z0-9_.:-]+$/;
const UNSAFE_HREF_CHAR_RE =
  /[\u0000-\u001f\u007f-\u009f\u061c\u200b-\u200f\u202a-\u202e\u2066-\u2069\ufeff]/;
const SAFE_LOCAL_URL_AT_RE =
  /^url\s*\(\s*(?:"#[A-Za-z0-9_.:-]+"|'#[A-Za-z0-9_.:-]+'|#[A-Za-z0-9_.:-]+)\s*\)/i;
const CSS_COMMENT_RE = /\/\*[\s\S]*?(?:\*\/|$)/g;
const SVG_DROP_TAGS = new Set([
  "script",
  "foreignobject",
  "iframe",
  "object",
  "embed",
  "image",
  "feimage",
  "animate",
  "animatemotion",
  "animatetransform",
  "discard",
  "set",
]);

let scopeSeq = 0;

function utf8ToBase64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

function hasUnsafeCssUrl(raw: string): boolean {
  const cleaned = raw.replace(CSS_COMMENT_RE, "");
  // 纵深防御：拒绝 CSS 反斜杠转义（如 `\75 rl(...)`），防止绕过 `url(` 校验。
  if (cleaned.includes("\\")) return true;
  const re = /url\s*\(/gi;
  let match: RegExpExecArray | null;
  while ((match = re.exec(cleaned)) !== null) {
    if (!SAFE_LOCAL_URL_AT_RE.test(cleaned.slice(match.index))) return true;
  }
  return false;
}

function isSafeFragmentHref(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || UNSAFE_HREF_CHAR_RE.test(trimmed)) return false;
  return SAFE_FRAGMENT_HREF_RE.test(trimmed);
}

function removeAttr(el: Element, attr: Attr) {
  if (attr.namespaceURI) el.removeAttributeNS(attr.namespaceURI, attr.localName);
  else el.removeAttribute(attr.name);
}

function readUseTargetId(el: Element): string | null {
  const hrefAttrs = [...el.attributes].filter((attr) => {
    const name = attr.name.toLowerCase();
    const local = attr.localName.toLowerCase();
    return name === "href" || name === "xlink:href" || local === "href";
  });
  if (hrefAttrs.length === 0) return null;
  let targetId: string | null = null;
  for (const attr of hrefAttrs) {
    if (!isSafeFragmentHref(attr.value)) return null;
    const id = attr.value.trim().slice(1);
    if (targetId === null) targetId = id;
    else if (targetId !== id) return null;
  }
  return targetId;
}

function exceedsUseExpansionBudget(root: Element): boolean {
  const byId = new Map<string, Element>();
  for (const el of [root, ...root.querySelectorAll("[id]")]) {
    // 保留原始 id，防止 `<g id=" a ">` 空白填充诱饵遮蔽真实 `<g id="a">`。
    const id = el.getAttribute("id");
    if (id && !byId.has(id)) byId.set(id, el);
  }
  const cache = new Map<string, number>();
  const visiting = new Set<string>();

  const subtreeCost = (el: Element): number | null => {
    const tag = (el.localName || el.tagName).toLowerCase();
    let cost = 1;
    if (tag === "use") {
      const refId = readUseTargetId(el);
      if (refId) {
        const refCost = idCost(refId);
        if (refCost === null) return null;
        cost += refCost;
        if (cost > MAX_INLINE_SVG_NODES) return null;
      }
    }
    for (const child of el.children) {
      const c = subtreeCost(child);
      if (c === null) return null;
      cost += c;
      if (cost > MAX_INLINE_SVG_NODES) return null;
    }
    return cost;
  };

  const idCost = (id: string): number | null => {
    if (visiting.has(id)) return null;
    const cached = cache.get(id);
    if (cached !== undefined) return cached;
    const target = byId.get(id);
    if (!target) return 0;
    visiting.add(id);
    const cost = subtreeCost(target);
    visiting.delete(id);
    if (cost === null) return null;
    cache.set(id, cost);
    return cost;
  };

  let total = root.querySelectorAll("*").length + 1;
  if (total > MAX_INLINE_SVG_NODES) return true;
  for (const el of root.querySelectorAll("use")) {
    const refId = readUseTargetId(el);
    if (!refId) continue;
    const cost = idCost(refId);
    if (cost === null) return true;
    total += cost;
    if (total > MAX_INLINE_SVG_NODES) return true;
  }
  return false;
}

function sanitizeSvgAttrs(el: Element, tag: string) {
  for (const attr of [...el.attributes]) {
    const name = attr.name.toLowerCase();
    const local = attr.localName.toLowerCase();
    const compact = attr.value.replace(/[\u0000-\s]+/g, "");
    if (name.startsWith("on")) {
      removeAttr(el, attr);
    } else if (
      name === "xml:base" ||
      (local === "base" && attr.prefix?.toLowerCase() === "xml") ||
      name === "ping"
    ) {
      removeAttr(el, attr);
    } else if (name === "href" || name === "xlink:href" || local === "href") {
      const ok =
        tag === "use" ? isSafeFragmentHref(attr.value) : isSafeSvgHref(attr.value, tag === "a");
      if (!ok) removeAttr(el, attr);
    } else if (name === "style") {
      const cleaned = cleanCssDeclarations(attr.value);
      if (!cleaned) removeAttr(el, attr);
      else if (cleaned !== attr.value) el.setAttribute(attr.name, cleaned);
    } else if ((tag === "a" && name === "target") || name === "xlink:show" || local === "show") {
      removeAttr(el, attr);
    } else if (
      /^(?:javascript|vbscript|data):/i.test(compact) ||
      /(?:javascript|vbscript):/i.test(compact) ||
      hasUnsafeCssUrl(attr.value)
    ) {
      removeAttr(el, attr);
    }
  }
}

/** 将静态 SVG 文本安全清洗并编码为 `data:image/svg+xml;base64,...`；超限、畸形或存在循环 `<use>` 时返回 null。 */
export function sanitizeSvgToDataUrl(raw: string): string | null {
  if (typeof DOMParser !== "function" || typeof XMLSerializer !== "function") return null;
  if (raw.length > MAX_INLINE_SVG_BYTES) return null;
  if (/<!\s*ENTITY\b/i.test(raw)) return null;
  if (new TextEncoder().encode(raw).byteLength > MAX_INLINE_SVG_BYTES) return null;
  try {
    const doc = new DOMParser().parseFromString(raw, "image/svg+xml");
    const root = doc.documentElement;
    if (
      !root ||
      doc.getElementsByTagName("parsererror").length > 0 ||
      root.namespaceURI !== SVG_NS ||
      (root.localName || root.tagName).toLowerCase() !== "svg"
    ) {
      return null;
    }
    const descendants = root.querySelectorAll("*");
    if (descendants.length + 1 > MAX_INLINE_SVG_NODES) return null;

    const rawId = root.getAttribute("id")?.trim() ?? "";
    const scopeId = /^mmd-[A-Za-z0-9_-]+$/.test(rawId)
      ? rawId
      : `mmd-svg-preview-${(scopeSeq += 1)}`;
    if (rawId !== scopeId) root.setAttribute("id", scopeId);

    const doomed: Element[] = [];
    for (const el of [root, ...descendants]) {
      if (el.namespaceURI !== SVG_NS) {
        doomed.push(el);
        continue;
      }
      const tag = (el.localName || el.tagName).toLowerCase();
      if (SVG_DROP_TAGS.has(tag)) {
        doomed.push(el);
        continue;
      }
      if (tag === "use" && !readUseTargetId(el)) {
        doomed.push(el);
        continue;
      }
      if (tag === "style") {
        const scoped = sanitizeSvgStyle(el.textContent ?? "", scopeId, 0, rawId || undefined);
        if (!scoped) doomed.push(el);
        else el.textContent = scoped;
      }
      sanitizeSvgAttrs(el, tag);
    }
    for (const el of doomed) el.remove();
    if (exceedsUseExpansionBudget(root)) return null;

    const serialized = new XMLSerializer().serializeToString(root);
    if (new TextEncoder().encode(serialized).byteLength > MAX_INLINE_SVG_BYTES) return null;
    return `data:image/svg+xml;base64,${utf8ToBase64(serialized)}`;
  } catch {
    return null;
  }
}

/** 先按 base64 长度做前置拒绝，再严格 UTF-8 解码并走 SVG 净化。 */
export function resolveSvgBase64ToDataUrl(dataBase64: string): string | null {
  if (dataBase64.length > Math.ceil(MAX_INLINE_SVG_BYTES / 3) * 4 + 4) return null;
  try {
    const bytes = base64ToBytes(dataBase64);
    if (bytes.byteLength > MAX_INLINE_SVG_BYTES) return null;
    const decoded = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    return sanitizeSvgToDataUrl(decoded);
  } catch {
    return null;
  }
}
