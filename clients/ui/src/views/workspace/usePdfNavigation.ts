// PDF 导航与搜索 Hook：目录大纲解析、窄容器点选自动收起、跨页防抖搜索、文本层高亮与返回键逐级退出。

import {
  type RefObject,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { PDFDocumentProxy } from "pdfjs-dist/legacy/build/pdf.mjs";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { collectCrossNodeMatches, prefersReducedMotion } from "./markdownHighlight";
import styles from "./PdfPreview.module.css";

const MAX_OUTLINE_ITEMS = 200;
const MAX_OUTLINE_DEPTH = 32;
const MAX_SEARCH_CACHE_CHARS = 4_000_000;
const MAX_SEARCH_HITS = 2000;
const SEARCH_DEBOUNCE_MS = 180;
const NARROW_OUTLINE_MAX_WIDTH = 480;

type PdfPageProxy = Awaited<ReturnType<PDFDocumentProxy["getPage"]>>;

interface PdfPageLeaseEntry {
  proxy: PdfPageProxy | null;
  pending: Promise<PdfPageProxy> | null;
  refs: number;
}

const pdfPageLeases = new WeakMap<PDFDocumentProxy, Map<number, PdfPageLeaseEntry>>();

function getDocPageMap(pdf: PDFDocumentProxy): Map<number, PdfPageLeaseEntry> {
  let map = pdfPageLeases.get(pdf);
  if (!map) {
    map = new Map();
    pdfPageLeases.set(pdf, map);
  }
  return map;
}

function safeCleanupPage(proxy: PdfPageProxy | null | undefined) {
  if (!proxy) return;
  try {
    proxy.cleanup();
  } catch {
    // 页面代理或文档已销毁时忽略清理异常。
  }
}

/** 申请 PDF 页面代理并递增共享引用计数（复用并发在途 `getPage`）；调用方必须在 `try/finally` 中配对调用 `releasePage`。 */
export async function acquirePage(pdf: PDFDocumentProxy, page: number): Promise<PdfPageProxy> {
  const map = getDocPageMap(pdf);
  let entry = map.get(page);
  if (!entry) {
    entry = { proxy: null, pending: null, refs: 0 };
    map.set(page, entry);
  }
  entry.refs += 1;
  try {
    if (entry.proxy) return entry.proxy;
    let load = entry.pending;
    if (!load) {
      const targetEntry = entry;
      load = pdf.getPage(page).then(
        (proxy) => {
          if (targetEntry.pending === load) targetEntry.pending = null;
          if (map.get(page) !== targetEntry && targetEntry.refs === 0) {
            safeCleanupPage(proxy);
            return proxy;
          }
          targetEntry.proxy = proxy;
          return proxy;
        },
        (err: unknown) => {
          if (targetEntry.pending === load) targetEntry.pending = null;
          throw err;
        },
      );
      entry.pending = load;
    }
    const proxy = await load;
    if (map.get(page) === entry && !entry.proxy) entry.proxy = proxy;
    return proxy;
  } catch (err) {
    entry.refs = Math.max(0, entry.refs - 1);
    if (entry.refs === 0 && !entry.proxy && !entry.pending && map.get(page) === entry) {
      map.delete(page);
    }
    throw err;
  }
}

/** 归还 PDF 页面代理；当引用计数归零且非当前展示页时先移除表项再安全 `cleanup()`。 */
export function releasePage(pdf: PDFDocumentProxy, page: number, keepAlive: boolean): void {
  const map = pdfPageLeases.get(pdf);
  const entry = map?.get(page);
  if (!entry) return;
  entry.refs = Math.max(0, entry.refs - 1);
  if (entry.refs === 0 && !keepAlive) {
    const proxy = entry.proxy;
    entry.proxy = null;
    entry.pending = null;
    map?.delete(page);
    safeCleanupPage(proxy);
  }
}

/** 当前展示页切换或卸载时释放已无在途引用的缓存页面代理。 */
export function cleanupIdlePage(pdf: PDFDocumentProxy | null, page: number): void {
  if (!pdf) return;
  const map = pdfPageLeases.get(pdf);
  const entry = map?.get(page);
  if (!entry || entry.refs > 0 || entry.pending) return;
  const proxy = entry.proxy;
  entry.proxy = null;
  map?.delete(page);
  safeCleanupPage(proxy);
}

export interface OutlineNode {
  title: string;
  dest: unknown;
  items?: OutlineNode[];
}

interface FlatOutlineItem {
  id: string;
  title: string;
  level: number;
  dest: unknown;
}

interface PdfSearchHit {
  page: number;
  matchIndexInPage: number;
}

export function flattenOutline(nodes: OutlineNode[] | null | undefined): FlatOutlineItem[] {
  if (!Array.isArray(nodes) || nodes.length === 0) return [];
  const out: FlatOutlineItem[] = [];
  const visited = new WeakSet<object>();
  const walk = (list: OutlineNode[], level: number) => {
    if (level > MAX_OUTLINE_DEPTH || !Array.isArray(list)) return;
    for (const node of list) {
      if (out.length >= MAX_OUTLINE_ITEMS) return;
      if (!node || typeof node !== "object" || visited.has(node)) continue;
      visited.add(node);
      const title = typeof node.title === "string" ? node.title.trim() : "";
      if (title) {
        out.push({ id: `${out.length}-${level}`, title, level, dest: node.dest });
      }
      if (Array.isArray(node.items) && node.items.length > 0) {
        walk(node.items, level + 1);
      }
    }
  };
  walk(nodes, 0);
  return out;
}

async function resolveOutlinePage(pdf: PDFDocumentProxy, dest: unknown): Promise<number | null> {
  try {
    const resolved =
      typeof dest === "string" ? await pdf.getDestination(dest) : Array.isArray(dest) ? dest : null;
    if (!resolved || resolved.length === 0 || pdf.numPages <= 0) return null;
    const ref = resolved[0] as Parameters<PDFDocumentProxy["getPageIndex"]>[0];
    if (typeof ref === "number") {
      if (!Number.isInteger(ref) || ref < 0) return null;
      return Math.min(pdf.numPages, Math.max(1, ref + 1));
    }
    const idx = await pdf.getPageIndex(ref);
    if (!Number.isInteger(idx) || idx < 0) return null;
    return Math.min(pdf.numPages, Math.max(1, idx + 1));
  } catch {
    return null;
  }
}

function applyTextLayerHighlights(
  container: HTMLDivElement | null,
  query: string,
  activeMatchIndexInPage: number | null,
) {
  if (!container) return;
  const hitCls = styles.textHit ?? "";
  const activeCls = styles.textHitActive ?? "";
  const spans = container.querySelectorAll("span");
  spans.forEach((span) => {
    if (hitCls) span.classList.remove(hitCls);
    if (activeCls) span.classList.remove(activeCls);
  });
  const needle = query.trim().replace(/\s+/g, " ");
  if (!needle) return;
  // 与跨页文本提取保持一致的 `" "` 节点拼接与空白折叠策略，确保跨 span 短语与多空白精确映射。
  const matches = collectCrossNodeMatches(container, needle, {
    separatorBetweenNodes: " ",
    collapseWhitespace: true,
  });
  let activeSpan: HTMLElement | null = null;
  for (let i = 0; i < matches.length; i += 1) {
    const match = matches[i]!;
    const isTarget = activeMatchIndexInPage !== null && i === activeMatchIndexInPage;
    for (const textNode of match.nodes) {
      const span = textNode.parentElement?.closest("span") ?? textNode.parentElement;
      if (!span) continue;
      if (hitCls) span.classList.add(hitCls);
      if (isTarget) {
        if (activeCls) span.classList.add(activeCls);
        if (!activeSpan) activeSpan = span;
      }
    }
  }
  if (activeSpan) {
    activeSpan.scrollIntoView?.({
      block: "center",
      behavior: prefersReducedMotion() ? "auto" : "smooth",
    });
  }
}

export function usePdfNavigation(opts: {
  pdf: PDFDocumentProxy | null;
  pdfRef: RefObject<PDFDocumentProxy | null>;
  page: number;
  currentPageRef: RefObject<number>;
  active: boolean;
  fullscreen?: boolean;
  rendering: boolean;
  textLayerTick: number;
  textLayerRef: RefObject<HTMLDivElement | null>;
  onSelectPage: (nextPage: number) => void;
  onJumpPage: (nextPage: number) => void;
}) {
  const {
    pdf,
    pdfRef,
    page,
    currentPageRef,
    active,
    fullscreen,
    rendering,
    textLayerTick,
    textLayerRef,
    onSelectPage,
    onJumpPage,
  } = opts;
  const outlineSeqRef = useRef(0);
  const pageTextCacheRef = useRef<Map<number, string>>(new Map());
  const searchCacheCharsRef = useRef(0);
  const [outline, setOutline] = useState<FlatOutlineItem[]>([]);
  const [outlineOpen, setOutlineOpen] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [searchHits, setSearchHits] = useState<PdfSearchHit[]>([]);
  const [activeHitIdx, setActiveHitIdx] = useState(0);

  const resetForDocument = useCallback(() => {
    outlineSeqRef.current += 1;
    setOutline([]);
    setOutlineOpen(false);
    setSearchOpen(false);
    setSearchQuery("");
    setSearchHits([]);
    setActiveHitIdx(0);
    pageTextCacheRef.current = new Map();
    searchCacheCharsRef.current = 0;
  }, []);

  const bumpOutlineSeq = useCallback(() => {
    outlineSeqRef.current += 1;
  }, []);

  // 跨页关键词搜索（词变更立即清旧命中、带 180ms 防抖、4MB 缓存上限，且不清理当前展示页资源）。
  useEffect(() => {
    const needle = searchQuery.trim().replace(/\s+/g, " ").toLowerCase();
    setSearchHits([]);
    setActiveHitIdx(0);
    if (!pdf || pdf.numPages <= 0 || !searchOpen || !needle) {
      return;
    }
    let cancelled = false;
    const pageAtSearchStart = currentPageRef.current;
    const timer = window.setTimeout(() => {
      void (async () => {
        const hits: PdfSearchHit[] = [];
        for (let p = 1; p <= pdf.numPages; p += 1) {
          if (cancelled || hits.length >= MAX_SEARCH_HITS) break;
          let text = pageTextCacheRef.current.get(p);
          if (text === undefined) {
            let acquired = false;
            try {
              const pdfPage = await acquirePage(pdf, p);
              acquired = true;
              if (cancelled) return;
              const content = await pdfPage.getTextContent();
              text = content.items
                .map((item) => ("str" in item ? item.str : ""))
                .filter((str) => str.length > 0)
                .join(" ")
                .replace(/\s+/g, " ")
                .trim()
                .toLowerCase();
              if (searchCacheCharsRef.current + text.length <= MAX_SEARCH_CACHE_CHARS) {
                pageTextCacheRef.current.set(p, text);
                searchCacheCharsRef.current += text.length;
              }
            } catch {
              text = "";
            } finally {
              if (acquired) {
                const isCurrentDisplayed = pdfRef.current === pdf && p === currentPageRef.current;
                releasePage(pdf, p, isCurrentDisplayed);
              }
            }
          }
          if (cancelled) return;
          let offset = 0;
          let matchIndexInPage = 0;
          while (offset <= text.length - needle.length && hits.length < MAX_SEARCH_HITS) {
            const idx = text.indexOf(needle, offset);
            if (idx < 0) break;
            hits.push({ page: p, matchIndexInPage });
            matchIndexInPage += 1;
            offset = idx + Math.max(1, needle.length);
          }
        }
        if (!cancelled) {
          setSearchHits(hits);
          setActiveHitIdx(0);
          const firstHit = hits[0];
          if (firstHit && currentPageRef.current === pageAtSearchStart) {
            outlineSeqRef.current += 1;
            onJumpPage(firstHit.page);
          }
        }
      })();
    }, SEARCH_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [pdf, pdfRef, searchOpen, searchQuery, currentPageRef, onJumpPage]);

  const safeHitIdx = searchHits.length > 0 ? activeHitIdx % searchHits.length : 0;
  const activeHit = searchHits[safeHitIdx] ?? null;

  // 当前页渲染完成或搜索状态变化时刷新文本层命中高亮。
  useEffect(() => {
    if (rendering) return;
    if (!searchOpen || !searchQuery.trim()) {
      applyTextLayerHighlights(textLayerRef.current, "", null);
      return;
    }
    const pageHit = activeHit && activeHit.page === page ? activeHit.matchIndexInPage : null;
    applyTextLayerHighlights(textLayerRef.current, searchQuery, pageHit);
  }, [rendering, searchOpen, searchQuery, activeHit, page, textLayerTick, textLayerRef]);

  const closeSearch = useCallback(() => {
    setSearchOpen(false);
    setSearchQuery("");
  }, []);

  const [detectedFullscreen, setDetectedFullscreen] = useState(false);
  useLayoutEffect(() => {
    if (fullscreen !== undefined) return;
    const next = Boolean(textLayerRef.current?.closest('[data-fullscreen-overlay="true"]'));
    setDetectedFullscreen((prev) => (prev === next ? prev : next));
  }, [fullscreen, active, searchOpen, outlineOpen, textLayerTick, textLayerRef]);
  const inFullscreen = fullscreen ?? detectedFullscreen;

  useEffect(() => {
    if (!active || (!searchOpen && !outlineOpen)) return;
    return registerBackHandler(
      () => {
        const host = textLayerRef.current?.closest('[data-fullscreen-overlay="true"]');
        const dialogs = document.querySelectorAll('[role="dialog"]');
        if (dialogs.length > 0 && dialogs[dialogs.length - 1] !== host) return false;
        if (searchOpen) {
          closeSearch();
          return true;
        }
        setOutlineOpen(false);
        return true;
      },
      inFullscreen ? BACK_PRIORITY.modal + 1 : BACK_PRIORITY.overlay,
    );
  }, [active, searchOpen, outlineOpen, closeSearch, inFullscreen, textLayerRef]);

  const jumpToHit = useCallback(
    (nextIdx: number) => {
      if (searchHits.length === 0) return;
      const wrapped = ((nextIdx % searchHits.length) + searchHits.length) % searchHits.length;
      setActiveHitIdx(wrapped);
      const hit = searchHits[wrapped];
      if (hit && hit.page !== page) {
        outlineSeqRef.current += 1;
        onJumpPage(hit.page);
      }
    },
    [searchHits, page, onJumpPage],
  );

  const selectOutlineItem = useCallback(
    (item: FlatOutlineItem, containerWidth: number) => {
      if (!pdf) return;
      const seq = ++outlineSeqRef.current;
      void resolveOutlinePage(pdf, item.dest).then((targetPage) => {
        if (outlineSeqRef.current !== seq || pdfRef.current !== pdf || !targetPage) return;
        onSelectPage(targetPage);
        if (containerWidth > 0 && containerWidth <= NARROW_OUTLINE_MAX_WIDTH) {
          setOutlineOpen(false);
        }
      });
    },
    [pdf, pdfRef, onSelectPage],
  );

  const outlineTitle = useMemo(() => `目录 (${outline.length})`, [outline.length]);

  return {
    outline,
    setOutline,
    outlineOpen,
    setOutlineOpen,
    outlineTitle,
    searchOpen,
    setSearchOpen,
    searchQuery,
    setSearchQuery,
    searchHits,
    safeHitIdx,
    closeSearch,
    jumpToHit,
    selectOutlineItem,
    resetForDocument,
    bumpOutlineSeq,
  };
}
