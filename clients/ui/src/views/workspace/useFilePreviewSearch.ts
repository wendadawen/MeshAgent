// 文件预览搜索、全屏焦点陷阱与快捷键 Hook（从 filePreview.tsx 拆出保持单文件精简）。

import {
  type RefObject,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { isNativeImeEvent } from "../../components/keys";
import { registerEscapeHandler, useFocusTrap } from "../../components/overlays";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { popNativeBrowserOverlay, pushNativeBrowserOverlay } from "../../state/desktopBrowser";
import { useMesh } from "../../state/store";
import { findMatchingLineNumbers } from "./filePreviewHelpers";
import {
  applyMarkdownSearchHighlight,
  clearMarkdownSearchHighlight,
  createHighlightOwner,
} from "./markdownHighlight";

export function useFilePreviewSearch(opts: {
  sessionId: string;
  active: boolean;
  binary: boolean;
  deleted?: boolean;
  isMdPreview: boolean;
  viewMode: "preview" | "source" | "diff";
  lines: readonly string[];
  fileContent: string;
  rootRef: RefObject<HTMLDivElement | null>;
  mdRootRef: RefObject<HTMLDivElement | null>;
  onSwitchToSourceForSearch: () => void;
  onRecordLine?: (line: number) => void;
  onBack: () => void;
}) {
  const {
    sessionId,
    active,
    binary,
    deleted,
    isMdPreview,
    viewMode,
    lines,
    fileContent,
    rootRef,
    mdRootRef,
    onSwitchToSourceForSearch,
    onRecordLine,
    onBack,
  } = opts;
  const composerInsertTick = useMesh((s) =>
    s.composerInsert?.sessionId === sessionId ? s.composerInsert.tick : null,
  );
  const [fullscreen, setFullscreen] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchQuery, setSearchQuery] = useState("");
  const [activeHitIdx, setActiveHitIdx] = useState(0);
  const [searchNavTick, setSearchNavTick] = useState(0);
  const [searchFocusTick, setSearchFocusTick] = useState(0);
  const [mdSearchTotal, setMdSearchTotal] = useState(0);

  const highlightOwnerRef = useRef<symbol | null>(null);
  if (highlightOwnerRef.current === null) {
    highlightOwnerRef.current = createHighlightOwner();
  }
  const prevInsertTickRef = useRef(composerInsertTick);
  const skipFocusRestoreRef = useRef(false);
  const preSearchFocusRef = useRef<HTMLElement | null>(null);
  const isFullscreen = fullscreen && active;

  useEffect(() => {
    if (isFullscreen) skipFocusRestoreRef.current = false;
  }, [isFullscreen]);

  useEffect(() => {
    if (!active && fullscreen) setFullscreen(false);
  }, [active, fullscreen]);

  // 外部插入路径到输入框时同步退出全屏并摘除 data-fullscreen-overlay，避免焦点被遮罩吞掉。
  useLayoutEffect(() => {
    const prev = prevInsertTickRef.current;
    prevInsertTickRef.current = composerInsertTick;
    if (composerInsertTick !== null && composerInsertTick !== prev && fullscreen) {
      skipFocusRestoreRef.current = true;
      setFullscreen(false);
    }
  }, [composerInsertTick, fullscreen]);

  useEffect(() => {
    if (!isFullscreen) return;
    pushNativeBrowserOverlay();
    return () => popNativeBrowserOverlay();
  }, [isFullscreen]);

  useFocusTrap(rootRef, isFullscreen, () => !skipFocusRestoreRef.current);

  // 全屏态仅以 CSS 覆盖视口而不 Portal 重挂子树，同时通知宿主工作区面板解除 contain/transform 裁切。
  useEffect(() => {
    const panel = rootRef.current?.closest("[data-workspace-panel]");
    if (!panel || panel === rootRef.current) return;
    if (isFullscreen) panel.setAttribute("data-fullscreen-child", "true");
    else panel.removeAttribute("data-fullscreen-child");
    return () => panel.removeAttribute("data-fullscreen-child");
  }, [isFullscreen, rootRef]);

  const onBackRef = useRef(onBack);
  onBackRef.current = onBack;
  const searchOpenRef = useRef(searchOpen);
  searchOpenRef.current = searchOpen;
  const isFullscreenRef = useRef(isFullscreen);
  isFullscreenRef.current = isFullscreen;

  const closeSearch = useCallback(() => {
    const wasOpen = searchOpenRef.current;
    searchOpenRef.current = false;
    setSearchOpen(false);
    setSearchQuery("");
    setMdSearchTotal(0);
    clearMarkdownSearchHighlight(mdRootRef.current, highlightOwnerRef.current ?? undefined);
    const prev = preSearchFocusRef.current;
    preSearchFocusRef.current = null;
    if (!wasOpen) return;
    if (prev?.isConnected && rootRef.current?.contains(prev)) {
      prev.focus({ preventScroll: true });
    } else if (
      document.activeElement === document.body ||
      rootRef.current?.contains(document.activeElement)
    ) {
      rootRef.current?.focus({ preventScroll: true });
    }
  }, [mdRootRef, rootRef]);

  useEffect(() => {
    if (deleted && viewMode !== "diff" && searchOpen) closeSearch();
  }, [deleted, viewMode, searchOpen, closeSearch]);

  // 全屏预览属于 modal 层，优先级高于底层聊天搜索栏（overlay），防止物理返回键穿透关闭底层浮层。
  useEffect(() => {
    if (!active) return;
    return registerBackHandler(
      () => {
        if (searchOpenRef.current) {
          closeSearch();
          return true;
        }
        if (isFullscreenRef.current) {
          setFullscreen(false);
          return true;
        }
        onBackRef.current();
        return true;
      },
      isFullscreen ? BACK_PRIORITY.modal : BACK_PRIORITY.view,
    );
  }, [active, isFullscreen, closeSearch]);

  useEffect(() => {
    if (!active) return;
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "f" && !e.shiftKey && !e.altKey) {
        const allowDeletedInDiff = Boolean(deleted && viewMode === "diff");
        if (
          e.defaultPrevented ||
          isNativeImeEvent(e) ||
          binary ||
          (deleted && !allowDeletedInDiff) ||
          Array.from(
            document.querySelectorAll(
              '[role="dialog"], [role="menu"], [role="listbox"], [data-mesh-popover]',
            ),
          ).some((el) => el !== rootRef.current)
        ) {
          return;
        }
        // 非全屏严格按焦点/事件归属接管 Cmd/Ctrl+F，避免误抢对话区快捷键。
        const inPreview =
          (e.target instanceof Node && Boolean(rootRef.current?.contains(e.target))) ||
          (document.activeElement instanceof Node &&
            Boolean(rootRef.current?.contains(document.activeElement)));
        if (!isFullscreen && !inPreview) return;
        e.preventDefault();
        e.stopPropagation();
        if (viewMode === "diff") {
          setSearchFocusTick((t) => t + 1);
          setSearchOpen(true);
          return;
        }
        if (!isMdPreview && viewMode !== "source") {
          onSwitchToSourceForSearch();
        }
        if (searchOpenRef.current) {
          const input = rootRef.current?.querySelector<HTMLInputElement>(
            'input[type="search"], [role="search"] input',
          );
          input?.focus({ preventScroll: true });
          input?.select();
          return;
        }
        if (document.activeElement instanceof HTMLElement) {
          preSearchFocusRef.current = document.activeElement;
        }
        setSearchOpen(true);
      }
    };
    const offEscape = isFullscreen
      ? registerEscapeHandler(() => {
          if (searchOpen) closeSearch();
          else setFullscreen(false);
          return true;
        }, 1)
      : null;
    window.addEventListener("keydown", onKey);
    return () => {
      offEscape?.();
      window.removeEventListener("keydown", onKey);
    };
  }, [
    isFullscreen,
    active,
    searchOpen,
    binary,
    deleted,
    isMdPreview,
    viewMode,
    closeSearch,
    onSwitchToSourceForSearch,
    rootRef,
  ]);

  const matchedLineNos = useMemo(
    () =>
      searchOpen && !binary && !deleted && !isMdPreview && viewMode !== "diff"
        ? findMatchingLineNumbers(lines, searchQuery)
        : [],
    [searchOpen, binary, deleted, isMdPreview, viewMode, lines, searchQuery],
  );
  const matchedLineSet = useMemo(() => new Set(matchedLineNos), [matchedLineNos]);
  const safeHitIdx = matchedLineNos.length > 0 ? activeHitIdx % matchedLineNos.length : 0;
  const activeSearchLine = matchedLineNos[safeHitIdx] ?? null;
  const safeMdHitIdx = mdSearchTotal > 0 ? activeHitIdx % mdSearchTotal : 0;

  useEffect(() => {
    setActiveHitIdx(0);
  }, [searchQuery]);

  // Markdown 渲染态原地搜索高亮（零 DOM 撕裂、不踢回源码）。
  useEffect(() => {
    const owner = highlightOwnerRef.current ?? undefined;
    if (!isMdPreview || !searchOpen || deleted) {
      setMdSearchTotal(0);
      clearMarkdownSearchHighlight(mdRootRef.current, owner);
      return;
    }
    const result = applyMarkdownSearchHighlight(mdRootRef.current, searchQuery, activeHitIdx, {
      owner,
    });
    setMdSearchTotal(result.total);
  }, [
    isMdPreview,
    searchOpen,
    deleted,
    searchQuery,
    activeHitIdx,
    searchNavTick,
    fileContent,
    mdRootRef,
  ]);

  useEffect(() => {
    const owner = highlightOwnerRef.current ?? undefined;
    return () => clearMarkdownSearchHighlight(mdRootRef.current, owner);
  }, [mdRootRef]);

  const toggleSearch = useCallback(() => {
    if (binary || (deleted && viewMode !== "diff")) return;
    if (searchOpen) {
      closeSearch();
      return;
    }
    if (document.activeElement instanceof HTMLElement) {
      preSearchFocusRef.current = document.activeElement;
    }
    if (viewMode === "diff") {
      setSearchFocusTick((t) => t + 1);
      setSearchOpen(true);
      return;
    }
    if (!isMdPreview && viewMode !== "source") onSwitchToSourceForSearch();
    setSearchOpen(true);
  }, [binary, deleted, searchOpen, closeSearch, isMdPreview, viewMode, onSwitchToSourceForSearch]);

  const stepSearch = useCallback(
    (delta: -1 | 1) => {
      const count = isMdPreview ? mdSearchTotal : matchedLineNos.length;
      if (count <= 0) return;
      setSearchNavTick((n) => n + 1);
      const nextIdx = (activeHitIdx + delta + count) % count;
      setActiveHitIdx(nextIdx);
      if (!isMdPreview) {
        const nextLine = matchedLineNos[nextIdx];
        if (nextLine && nextLine >= 1) onRecordLine?.(nextLine);
      }
    },
    [isMdPreview, mdSearchTotal, matchedLineNos, activeHitIdx, onRecordLine],
  );

  return {
    isFullscreen,
    setFullscreen,
    searchOpen,
    setSearchOpen,
    searchFocusTick,
    searchQuery,
    setSearchQuery,
    closeSearch,
    toggleSearch,
    stepSearch,
    searchTotal: isMdPreview ? mdSearchTotal : matchedLineNos.length,
    searchActiveIndex: isMdPreview ? safeMdHitIdx : safeHitIdx,
    matchedLineSet,
    activeSearchLine,
    searchJumpKey: `${safeHitIdx}:${searchNavTick}`,
  };
}
