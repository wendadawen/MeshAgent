// Markdown 与 PDF 文本层共享的跨节点原地搜索高亮：
// 支持跨相邻行内元素（<strong>/<code>/语法高亮 <span>/PDF TextLayer span）连续匹配，
// 优先使用标准 CSS.highlights API（零 DOM 撕裂），在不支持的环境中安全回落到元素定位与滚动。

export const MD_SEARCH_HIGHLIGHT = "mesh-search";
export const MD_SEARCH_ACTIVE_HIGHLIGHT = "mesh-search-active";

/** 读取系统减弱动态偏好，供 Markdown / PDF 搜索滚动共享。 */
export function prefersReducedMotion(): boolean {
  return Boolean(
    typeof window !== "undefined" &&
    window.matchMedia?.("(prefers-reduced-motion: reduce)").matches,
  );
}
const MAX_MATCHES = 5000;
const BLOCK_SELECTOR =
  "p, li, h1, h2, h3, h4, h5, h6, blockquote, pre, tr, td, th, div, section, article";

type HighlightOwner = symbol | HTMLElement;
/** 当前持有全局 CSS.highlights 注册槽的实例标识，避免多预览并行或卸载时互相误清。 */
let activeHighlightOwner: HighlightOwner | null = null;

/** 创建独立的搜索高亮持有者 Token，供组件实例在卸载或切换时精准释放自己的全局高亮。 */
export function createHighlightOwner(): symbol {
  return Symbol("mesh-search-highlight");
}

interface TextMatch {
  startNode: Text;
  startOffset: number;
  endNode: Text;
  endOffset: number;
  nodes: Text[];
}

interface SearchHighlightResult {
  total: number;
  activeIndex: number;
  mode: "css-highlight" | "fallback" | "none";
}

interface HighlightLike {
  new (...ranges: AbstractRange[]): unknown;
}

interface CssHighlightsRegistry {
  set(name: string, highlight: unknown): void;
  delete(name: string): boolean;
}

interface TextSegment {
  node: Text;
  start: number;
  end: number;
  /** 仅当 `raw.toLowerCase().length !== raw.length` 时构建，将小写索引映射回原始 UTF-16 起止偏移。 */
  startMap?: Int32Array;
  endMap?: Int32Array;
}

function buildLowerOffsetMaps(
  raw: string,
  lowerLength: number,
): { startMap: Int32Array; endMap: Int32Array } {
  const startMap = new Int32Array(lowerLength);
  const endMap = new Int32Array(lowerLength);
  let lowerPos = 0;
  for (let rawPos = 0; rawPos < raw.length && lowerPos < lowerLength;) {
    const cp = raw.codePointAt(rawPos)!;
    const rawStep = cp > 0xffff ? 2 : 1;
    const rawEnd = rawPos + rawStep;
    const chunkLower = raw.slice(rawPos, rawEnd).toLowerCase();
    for (let j = 0; j < chunkLower.length && lowerPos < lowerLength; j += 1) {
      startMap[lowerPos] = rawPos;
      endMap[lowerPos] = rawEnd;
      lowerPos += 1;
    }
    rawPos = rawEnd;
  }
  while (lowerPos < lowerLength) {
    startMap[lowerPos] = raw.length;
    endMap[lowerPos] = raw.length;
    lowerPos += 1;
  }
  return { startMap, endMap };
}

function getCssHighlights(): {
  registry: CssHighlightsRegistry;
  HighlightCtor: HighlightLike;
} | null {
  const g = globalThis as {
    CSS?: { highlights?: CssHighlightsRegistry };
    Highlight?: HighlightLike;
  };
  const registry = g.CSS?.highlights;
  const HighlightCtor = g.Highlight;
  if (!registry || typeof registry.set !== "function" || typeof registry.delete !== "function") {
    return null;
  }
  if (typeof HighlightCtor !== "function") return null;
  return { registry, HighlightCtor };
}

/** 探测当前运行环境是否支持 CSS Custom Highlight API。 */
function supportsCssHighlights(): boolean {
  return getCssHighlights() !== null;
}

function isSkippableParent(el: Element | null): boolean {
  if (!el) return true;
  if (el.closest("script, style, noscript, .katex-mathml")) return true;
  return false;
}

function findSegmentIndex(segments: readonly TextSegment[], offset: number): number {
  let lo = 0;
  let hi = segments.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const seg = segments[mid]!;
    if (offset < seg.start) hi = mid - 1;
    else if (offset >= seg.end) lo = mid + 1;
    else return mid;
  }
  return -1;
}

function buildNormalizedSegment(
  raw: string,
  prevEndedWithWs: boolean,
): { text: string; startMap: Int32Array; endMap: Int32Array; endedWithWs: boolean } {
  let text = "";
  const starts: number[] = [];
  const ends: number[] = [];
  let inWs = prevEndedWithWs;
  for (let i = 0; i < raw.length;) {
    const cp = raw.codePointAt(i)!;
    const step = cp > 0xffff ? 2 : 1;
    const end = i + step;
    const ch = raw.slice(i, end);
    if (/\s/.test(ch)) {
      if (!inWs) {
        text += " ";
        starts.push(i);
        ends.push(end);
        inWs = true;
      } else if (ends.length > 0) {
        ends[ends.length - 1] = end;
      }
      i = end;
      continue;
    }
    inWs = false;
    const lower = ch.toLowerCase();
    for (let j = 0; j < lower.length; j += 1) {
      text += lower[j]!;
      starts.push(i);
      ends.push(end);
    }
    i = end;
  }
  return {
    text,
    startMap: Int32Array.from(starts),
    endMap: Int32Array.from(ends),
    endedWithWs: inWs,
  };
}

/**
 * 跨相邻文本节点收集大小写不敏感的子串命中区间（支持 Markdown 行内标签跨越与 PDF 跨 span 短语匹配）。
 * - `separatorBetweenNodes`: 若提供（如 PDF TextLayer 传 `" "`），则在相邻非空文本节点之间插入该分隔符；
 *   默认按块级容器边界隔离（同块内行内节点无缝拼接，跨段落插入 `\n` 防止跨段误粘连）。
 * - `collapseWhitespace`: 若为 true，连续空白折叠为单个空格并保留精确原 UTF-16 偏移映射（与 PDF 跨页搜索对齐）。
 */
export function collectCrossNodeMatches(
  root: HTMLElement,
  query: string,
  opts?: { separatorBetweenNodes?: string; collapseWhitespace?: boolean },
): TextMatch[] {
  const collapseWs = Boolean(opts?.collapseWhitespace);
  const needle = (collapseWs ? query.trim().replace(/\s+/g, " ") : query.trim()).toLowerCase();
  if (!needle) return [];
  const doc = root.ownerDocument;
  const filter = (node: Node) => {
    if (node.nodeType !== Node.TEXT_NODE) return NodeFilter.FILTER_SKIP;
    if (!node.nodeValue || isSkippableParent(node.parentElement)) return NodeFilter.FILTER_REJECT;
    return NodeFilter.FILTER_ACCEPT;
  };
  const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT, filter);

  const segments: TextSegment[] = [];
  const parts: string[] = [];
  let cursor = 0;
  let prevBlock: Element | null = null;
  let prevEndedWithWs = true;
  const fixedSep = opts?.separatorBetweenNodes;

  let current = walker.nextNode();
  while (current) {
    const textNode = current as Text;
    const raw = textNode.nodeValue ?? "";
    if (raw.length > 0) {
      if (segments.length > 0) {
        if (fixedSep !== undefined) {
          if (fixedSep.length > 0 && !(collapseWs && prevEndedWithWs && /^\s+$/.test(fixedSep))) {
            parts.push(fixedSep);
            cursor += fixedSep.length;
            if (collapseWs && /\s$/.test(fixedSep)) prevEndedWithWs = true;
          }
        } else {
          const block = textNode.parentElement?.closest(BLOCK_SELECTOR) ?? null;
          if (block !== prevBlock) {
            parts.push("\n");
            cursor += 1;
            prevEndedWithWs = true;
          }
          prevBlock = block;
        }
      } else if (fixedSep === undefined) {
        prevBlock = textNode.parentElement?.closest(BLOCK_SELECTOR) ?? null;
      }
      if (collapseWs) {
        const norm = buildNormalizedSegment(raw, prevEndedWithWs);
        prevEndedWithWs = norm.endedWithWs;
        if (norm.text.length > 0) {
          const start = cursor;
          const end = start + norm.text.length;
          segments.push({
            node: textNode,
            start,
            end,
            startMap: norm.startMap,
            endMap: norm.endMap,
          });
          parts.push(norm.text);
          cursor = end;
        }
      } else {
        const lower = raw.toLowerCase();
        const start = cursor;
        const end = start + lower.length;
        segments.push(
          lower.length !== raw.length
            ? { node: textNode, start, end, ...buildLowerOffsetMaps(raw, lower.length) }
            : { node: textNode, start, end },
        );
        parts.push(lower);
        cursor = end;
      }
    }
    current = walker.nextNode();
  }

  if (segments.length === 0) return [];
  const joined = parts.join("");
  const matches: TextMatch[] = [];
  let offset = 0;

  while (offset <= joined.length - needle.length && matches.length < MAX_MATCHES) {
    const idx = joined.indexOf(needle, offset);
    if (idx < 0) break;
    const matchEnd = idx + needle.length;
    const startSegIdx = findSegmentIndex(segments, idx);
    const endSegIdx = findSegmentIndex(segments, matchEnd - 1);
    if (startSegIdx >= 0 && endSegIdx >= startSegIdx) {
      const startSeg = segments[startSegIdx]!;
      const endSeg = segments[endSegIdx]!;
      const nodes: Text[] = [];
      for (let i = startSegIdx; i <= endSegIdx; i += 1) {
        nodes.push(segments[i]!.node);
      }
      const localStart = idx - startSeg.start;
      const localEnd = matchEnd - endSeg.start;
      matches.push({
        startNode: startSeg.node,
        startOffset: startSeg.startMap ? startSeg.startMap[localStart]! : localStart,
        endNode: endSeg.node,
        endOffset: endSeg.endMap ? endSeg.endMap[localEnd - 1]! : localEnd,
        nodes,
      });
    }
    offset = idx + Math.max(1, needle.length);
  }
  return matches;
}

/** 遍历渲染态 Markdown DOM 中的可见文本节点，收集跨行内标签的子串命中区间。 */
export function collectMarkdownTextMatches(root: HTMLElement, query: string): TextMatch[] {
  return collectCrossNodeMatches(root, query);
}

/** 清理渲染态搜索高亮注册项与回落态标记（仅当调用方是当前持有者或无持有者时清理全局 CSS.highlights）。 */
export function clearMarkdownSearchHighlight(root?: HTMLElement | null, owner?: symbol) {
  const caller: HighlightOwner | null = owner ?? root ?? null;
  const canClearGlobal =
    caller === null || activeHighlightOwner === null || activeHighlightOwner === caller;
  if (canClearGlobal) {
    const api = getCssHighlights();
    if (api) {
      api.registry.delete(MD_SEARCH_HIGHLIGHT);
      api.registry.delete(MD_SEARCH_ACTIVE_HIGHLIGHT);
    }
    if (caller === null || activeHighlightOwner === caller) {
      activeHighlightOwner = null;
    }
  }
  if (root) {
    delete root.dataset.mdSearchTotal;
    const activeEls = root.querySelectorAll("[data-md-search-active]");
    activeEls.forEach((el) => el.removeAttribute("data-md-search-active"));
  }
}

/** 在渲染态 Markdown DOM 中应用原地搜索高亮，并自动将当前命中滚入视口。 */
export function applyMarkdownSearchHighlight(
  root: HTMLElement | null,
  query: string,
  activeIndex: number,
  options?: { scroll?: boolean; owner?: symbol },
): SearchHighlightResult {
  const owner = options?.owner;
  if (!root || !query.trim()) {
    clearMarkdownSearchHighlight(root, owner);
    return { total: 0, activeIndex: 0, mode: "none" };
  }

  // 每次重算前清除旧的回落态属性，保证不残留过期高亮标记。
  const prevActive = root.querySelectorAll("[data-md-search-active]");
  prevActive.forEach((el) => el.removeAttribute("data-md-search-active"));

  const matches = collectMarkdownTextMatches(root, query);
  const total = matches.length;
  if (total === 0) {
    clearMarkdownSearchHighlight(root, owner);
    root.dataset.mdSearchTotal = "0";
    return {
      total: 0,
      activeIndex: 0,
      mode: supportsCssHighlights() ? "css-highlight" : "fallback",
    };
  }

  const safeIndex = ((activeIndex % total) + total) % total;
  const activeMatch = matches[safeIndex];
  root.dataset.mdSearchTotal = String(total);

  const api = getCssHighlights();
  let mode: "css-highlight" | "fallback" = "fallback";
  if (api && typeof root.ownerDocument.createRange === "function") {
    try {
      const otherRanges: Range[] = [];
      let activeRange: Range | null = null;
      for (let i = 0; i < matches.length; i += 1) {
        const m = matches[i]!;
        const range = root.ownerDocument.createRange();
        range.setStart(m.startNode, m.startOffset);
        range.setEnd(m.endNode, m.endOffset);
        if (i === safeIndex) activeRange = range;
        else otherRanges.push(range);
      }
      activeHighlightOwner = owner ?? root;
      if (otherRanges.length > 0) {
        api.registry.set(MD_SEARCH_HIGHLIGHT, new api.HighlightCtor(...otherRanges));
      } else {
        api.registry.delete(MD_SEARCH_HIGHLIGHT);
      }
      if (activeRange) {
        api.registry.set(MD_SEARCH_ACTIVE_HIGHLIGHT, new api.HighlightCtor(activeRange));
      } else {
        api.registry.delete(MD_SEARCH_ACTIVE_HIGHLIGHT);
      }
      mode = "css-highlight";
    } catch {
      const holder = owner ?? root;
      if (activeHighlightOwner === holder) {
        api.registry.delete(MD_SEARCH_HIGHLIGHT);
        api.registry.delete(MD_SEARCH_ACTIVE_HIGHLIGHT);
        activeHighlightOwner = null;
      }
      mode = "fallback";
    }
  }

  const activeParent = activeMatch?.startNode.parentElement ?? null;
  if (activeMatch && mode === "fallback") {
    for (const node of activeMatch.nodes) {
      node.parentElement?.setAttribute("data-md-search-active", "true");
    }
  }
  if (activeParent && (options?.scroll ?? true)) {
    activeParent.scrollIntoView?.({
      block: "center",
      behavior: prefersReducedMotion() ? "auto" : "smooth",
    });
  }

  return { total, activeIndex: safeIndex, mode };
}
