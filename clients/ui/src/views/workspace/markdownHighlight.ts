// Markdown 渲染态原地搜索高亮：优先使用标准 CSS.highlights API（零 DOM 撕裂、不破坏数学公式与代码高亮），
// 在不支持 CSS.highlights 的旧 WebView / jsdom 环境中安全回落到文本节点匹配定位与滚动。

export const MD_SEARCH_HIGHLIGHT = "mesh-search";
export const MD_SEARCH_ACTIVE_HIGHLIGHT = "mesh-search-active";
const MAX_MATCHES = 5000;

export interface TextMatch {
  node: Text;
  start: number;
  end: number;
}

export interface SearchHighlightResult {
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
export function supportsCssHighlights(): boolean {
  return getCssHighlights() !== null;
}

function isSkippableParent(el: Element | null): boolean {
  if (!el) return true;
  if (el.closest("script, style, noscript, .katex-mathml")) return true;
  return false;
}

/** 遍历渲染态 DOM 中的可见文本节点，收集大小写不敏感的子串命中区间（跳过脚本与 KaTeX 隐藏 MathML）。 */
export function collectMarkdownTextMatches(root: HTMLElement, query: string): TextMatch[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return [];
  const rawNeedle = query.toLowerCase();
  const doc = root.ownerDocument;
  const filter = (node: Node) => {
    if (node.nodeType !== Node.TEXT_NODE) return NodeFilter.FILTER_SKIP;
    if (!node.nodeValue || isSkippableParent(node.parentElement)) return NodeFilter.FILTER_REJECT;
    return NodeFilter.FILTER_ACCEPT;
  };
  const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT, filter);
  const matches: TextMatch[] = [];
  let current = walker.nextNode();
  while (current && matches.length < MAX_MATCHES) {
    const textNode = current as Text;
    const content = (textNode.nodeValue ?? "").toLowerCase();
    let offset = 0;
    while (offset <= content.length - rawNeedle.length && matches.length < MAX_MATCHES) {
      const idx = content.indexOf(rawNeedle, offset);
      if (idx < 0) break;
      matches.push({ node: textNode, start: idx, end: idx + rawNeedle.length });
      offset = idx + Math.max(1, rawNeedle.length);
    }
    current = walker.nextNode();
  }
  return matches;
}

/** 清理渲染态搜索高亮注册项与回落态标记。 */
export function clearMarkdownSearchHighlight(root?: HTMLElement | null) {
  const api = getCssHighlights();
  if (api) {
    api.registry.delete(MD_SEARCH_HIGHLIGHT);
    api.registry.delete(MD_SEARCH_ACTIVE_HIGHLIGHT);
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
  options?: { scroll?: boolean },
): SearchHighlightResult {
  if (!root || !query.trim()) {
    clearMarkdownSearchHighlight(root);
    return { total: 0, activeIndex: 0, mode: "none" };
  }

  // 每次重算前清除旧的回落态属性，保证不残留过期高亮标记。
  const prevActive = root.querySelectorAll("[data-md-search-active]");
  prevActive.forEach((el) => el.removeAttribute("data-md-search-active"));

  const matches = collectMarkdownTextMatches(root, query);
  const total = matches.length;
  if (total === 0) {
    clearMarkdownSearchHighlight(root);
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
        range.setStart(m.node, m.start);
        range.setEnd(m.node, m.end);
        if (i === safeIndex) activeRange = range;
        else otherRanges.push(range);
      }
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
      api.registry.delete(MD_SEARCH_HIGHLIGHT);
      api.registry.delete(MD_SEARCH_ACTIVE_HIGHLIGHT);
      mode = "fallback";
    }
  }

  const activeParent = activeMatch?.node.parentElement ?? null;
  if (activeParent && mode === "fallback") {
    activeParent.setAttribute("data-md-search-active", "true");
  }
  if (activeParent && (options?.scroll ?? true)) {
    activeParent.scrollIntoView?.({ block: "center", behavior: "smooth" });
  }

  return { total, activeIndex: safeIndex, mode };
}
