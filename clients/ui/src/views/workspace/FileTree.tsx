// 已加载的目录树展示：扁平化节点 + 单 CSS 变量缩进引导线 + 超过 80 行固定行高虚拟滚动，文件图标按需懒加载。

import {
  memo,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type DragEvent,
  type MouseEvent,
  type RefObject,
} from "react";
import { Icon } from "../../components/Icon";
import { useFontScale } from "../../components/asyncHooks";
import { useVirtualWindow } from "../../components/useVirtualWindow";
import { formatBytes, formatFileMention, NARROW_MEDIA_QUERY } from "../../lib/format";
import type { FileEntry } from "../../state/types";
import { FILE_MENTION_DRAG_MIME } from "../../state/ui";
import {
  filterVisibleEntries,
  gitStatusTitle,
  resolveCompactFolderChain,
  sanitizeBidiDisplay,
  useSymbolIcons,
  type FileTreeFilter,
} from "./filesTreeHelpers";
import { PaneError } from "./fileReviewHelpers";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

type CompactFolderResult = ReturnType<typeof resolveCompactFolderChain>;

const VIRTUAL_THRESHOLD = 80;
const DESKTOP_ROW_HEIGHT = 28;
const MOBILE_ROW_HEIGHT = 36;
const TOUCH_ROW_QUERY = `${NARROW_MEDIA_QUERY}, (hover: none), (pointer: coarse)`;
const OVERSCAN_ROWS = 20;

function useTreeRowHeight(): number {
  const fontScale = useFontScale();
  const [touchRow, setTouchRow] = useState(
    () => typeof window !== "undefined" && Boolean(window.matchMedia?.(TOUCH_ROW_QUERY).matches),
  );

  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const media = window.matchMedia(TOUCH_ROW_QUERY);
    setTouchRow(media.matches);
    const onChange = (e: MediaQueryListEvent) => setTouchRow(e.matches);
    media.addEventListener("change", onChange);
    return () => media.removeEventListener("change", onChange);
  }, []);

  return (touchRow ? MOBILE_ROW_HEIGHT : DESKTOP_ROW_HEIGHT) * fontScale;
}

type FlatTreeNode =
  | { kind: "more"; key: string; rel: string; depth: number; visualDepth: number; error?: string }
  | {
      kind: "dir";
      key: string;
      depth: number;
      visualDepth: number;
      compact: CompactFolderResult;
      open: boolean;
      busy: boolean;
      statusTitle: string;
      ancestors: Set<string>;
    }
  | {
      kind: "file";
      key: string;
      depth: number;
      visualDepth: number;
      entry: FileEntry;
      statusTitle: string;
    };

function flattenTree(
  tree: Record<string, FileEntry[]>,
  expanded: Record<string, boolean>,
  loadingDir: Record<string, boolean>,
  filter: FileTreeFilter,
  pages?: Record<string, string | undefined>,
  errors?: Record<string, { text: string; after?: string }>,
): FlatTreeNode[] {
  const out: FlatTreeNode[] = [];
  const walk = (rel: string, depth: number, ancestors: Set<string>) => {
    if (ancestors.has(rel)) return;
    const rawEntries = tree[rel];
    const failed = errors?.[rel];
    if (!rawEntries && !failed) return;
    const entries = filterVisibleEntries(rawEntries ?? [], filter);
    const nextAncestors = new Set(ancestors);
    nextAncestors.add(rel);
    // 结构 depth 保持真实层级（供 aria-level 与方向键导航），视觉缩进上限仅作用于 data-depth。
    const visualDepth = Math.min(depth, 8);
    const tail: FlatTreeNode = {
      kind: "more",
      key: "/" + rel,
      rel,
      depth,
      visualDepth,
      error: failed?.text,
    };
    // 整层读取失败写在这层最上面；翻页失败留在原来「加载更多」的位置。
    const onTop = Boolean(failed && !failed.after);
    if (onTop) out.push(tail);
    for (const entry of entries) {
      if (entry.is_dir) {
        if (nextAncestors.has(entry.path)) continue;
        const compact = resolveCompactFolderChain(entry, tree, expanded, filter, nextAncestors);
        const open = Boolean(expanded[entry.path]);
        const busy = compact.chain.some((item) => Boolean(loadingDir[item.path]));
        const statusTitle = gitStatusTitle(compact.tail);
        out.push({
          kind: "dir",
          key: entry.path,
          depth,
          visualDepth,
          compact,
          open,
          busy,
          statusTitle,
          ancestors: nextAncestors,
        });
        if (open) {
          const chainAncestors = new Set(nextAncestors);
          for (let i = 0; i < compact.chain.length - 1; i += 1) {
            chainAncestors.add(compact.chain[i]!.path);
          }
          if (!chainAncestors.has(compact.tail.path)) {
            walk(compact.tail.path, depth + 1, chainAncestors);
          }
        }
      } else {
        out.push({
          kind: "file",
          key: entry.path,
          depth,
          visualDepth,
          entry,
          statusTitle: gitStatusTitle(entry),
        });
      }
    }
    if (!onTop && (failed || pages?.[rel])) out.push(tail);
  };
  walk("", 0, new Set());
  return out;
}

const handleCtxPos = (e: MouseEvent<HTMLElement>): { x: number; y: number } => {
  // 键盘 ContextMenu / Shift+F10 产生 (0,0)，改为锚定当前行元素右下偏内位置。
  if (e.clientX === 0 && e.clientY === 0) {
    const rect = e.currentTarget.getBoundingClientRect();
    return { x: rect.left + 24, y: rect.bottom };
  }
  return { x: e.clientX, y: e.clientY };
};

export const FileTree = memo(function FileTree(props: {
  tree: Record<string, FileEntry[]>;
  pages?: Record<string, string | undefined>;
  errors?: Record<string, { text: string; after?: string }>;
  onMore?: (rel: string) => void;
  expanded: Record<string, boolean>;
  loadingDir: Record<string, boolean>;
  filter: FileTreeFilter;
  visible?: boolean;
  focusDir?: { path: string; tick: number } | null;
  activeFilePath?: string | null;
  revealFileTick?: number;
  scrollRef?: RefObject<HTMLDivElement | null>;
  onToggle: (chain: FileEntry[], ancestors: Set<string>) => void;
  onOpen: (entry: FileEntry) => void;
  onInsert: (path: string) => void;
  onContextMenu?: (entry: FileEntry, x: number, y: number) => void;
}) {
  const {
    tree,
    expanded,
    loadingDir,
    filter,
    visible: isVisible = true,
    focusDir = null,
    activeFilePath = null,
    revealFileTick = 0,
    scrollRef,
    onToggle,
    onOpen,
    onInsert,
    onContextMenu,
  } = props;
  const handleDragStart = (e: DragEvent<HTMLElement>, entryPath: string) => {
    const mention = formatFileMention(entryPath);
    e.dataTransfer.setData(FILE_MENTION_DRAG_MIME, mention);
    e.dataTransfer.setData("text/plain", mention);
    e.dataTransfer.effectAllowed = "copy";
  };
  const handleCtx = (e: MouseEvent<HTMLElement>, entry: FileEntry) => {
    if (!onContextMenu) return;
    e.preventDefault();
    const pos = handleCtxPos(e);
    onContextMenu(entry, pos.x, pos.y);
  };
  const treeRef = useRef<HTMLDivElement | null>(null);
  const pendingFocusKeyRef = useRef<string | null>(null);
  const rowHeight = useTreeRowHeight();
  const icons = useSymbolIcons();
  const rootEntries = tree[""];
  const nodes = useMemo(
    () =>
      rootEntries ? flattenTree(tree, expanded, loadingDir, filter, props.pages, props.errors) : [],
    [rootEntries, tree, expanded, loadingDir, filter, props.pages, props.errors],
  );
  const focusIdx = useMemo(() => {
    if (!focusDir) return -1;
    return nodes.findIndex(
      (node) =>
        node.kind === "dir" && node.compact.chain.some((item) => item.path === focusDir.path),
    );
  }, [nodes, focusDir]);
  const activePathNorm = useMemo(
    () =>
      activeFilePath
        ? activeFilePath
            .trim()
            .replace(/\\/g, "/")
            .replace(/^(?:\.\/)+/, "")
            .replace(/\/+$/, "")
        : null,
    [activeFilePath],
  );
  const activeIdx = useMemo(() => {
    if (!activePathNorm) return -1;
    return nodes.findIndex((node) => node.kind === "file" && node.entry.path === activePathNorm);
  }, [nodes, activePathNorm]);
  const scrolledTickRef = useRef<number | null>(null);
  const alignedTickRef = useRef<number | null>(null);
  const scrolledActiveKeyRef = useRef<string | null>(null);
  const alignedActiveKeyRef = useRef<string | null>(null);
  const activeRevealKey = activePathNorm ? `${revealFileTick}:${activePathNorm}` : null;

  useLayoutEffect(() => {
    if (!isVisible || !focusDir || focusIdx < 0) return;
    if (scrolledTickRef.current === focusDir.tick) return;
    const scroller = scrollRef?.current;
    if (!scroller) return;
    scrolledTickRef.current = focusDir.tick;
    scroller.scrollTop = Math.max(0, (focusIdx - 1) * rowHeight);
  }, [isVisible, focusDir, focusIdx, rowHeight, scrollRef]);

  useLayoutEffect(() => {
    if (!isVisible || focusDir || !activeRevealKey || activeIdx < 0) return;
    if (scrolledActiveKeyRef.current === activeRevealKey) return;
    const scroller = scrollRef?.current;
    if (!scroller) return;
    scrolledActiveKeyRef.current = activeRevealKey;
    const rowTop = activeIdx * rowHeight;
    const viewH = scroller.clientHeight;
    if (
      viewH > 0 &&
      rowTop >= scroller.scrollTop &&
      rowTop + rowHeight <= scroller.scrollTop + viewH
    ) {
      alignedActiveKeyRef.current = activeRevealKey;
      return;
    }
    const targetH = viewH > 0 ? viewH : rowHeight * 6;
    scroller.scrollTop = Math.max(0, rowTop - Math.max(0, targetH - rowHeight) / 3);
  }, [isVisible, focusDir, activeRevealKey, activeIdx, rowHeight, scrollRef]);

  const { virtualized, start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef } =
    useVirtualWindow({
      count: nodes.length,
      rowHeight,
      threshold: VIRTUAL_THRESHOLD,
      overscan: OVERSCAN_ROWS,
      resolveScroller: () => scrollRef?.current ?? null,
      spacerCssVar: "--v-h",
      resetKey: `${isVisible ? 1 : 0}:${focusDir?.tick ?? 0}:${focusIdx}:${revealFileTick}:${activeIdx}`,
    });

  useEffect(() => {
    const key = pendingFocusKeyRef.current;
    if (!key) return;
    const container = treeRef.current;
    if (!container) return;
    const rows = container.querySelectorAll<HTMLButtonElement>("[data-tree-key]");
    for (const row of rows) {
      if (row.dataset.treeKey === key) {
        pendingFocusKeyRef.current = null;
        row.focus({ preventScroll: false });
        return;
      }
    }
  }, [start, end, nodes]);

  const focusNodeAtIndex = (idx: number) => {
    const clamped = Math.max(0, Math.min(idx, nodes.length - 1));
    const target = nodes[clamped];
    if (!target) return;
    const container = treeRef.current;
    if (container) {
      const rows = container.querySelectorAll<HTMLButtonElement>("[data-tree-key]");
      for (const row of rows) {
        if (row.dataset.treeKey === target.key) {
          pendingFocusKeyRef.current = null;
          row.focus({ preventScroll: false });
          return;
        }
      }
    }
    const scroller = scrollRef?.current;
    if (scroller) {
      pendingFocusKeyRef.current = target.key;
      const viewH = scroller.clientHeight || rowHeight * 10;
      const desired = Math.max(0, clamped * rowHeight - Math.max(0, viewH - rowHeight) / 2);
      scroller.scrollTop = desired;
    }
  };

  const handleRowKeyDown = (
    e: React.KeyboardEvent<HTMLButtonElement>,
    node: FlatTreeNode,
    idx: number,
  ) => {
    if (e.key === "ArrowDown") {
      if (idx + 1 < nodes.length) {
        e.preventDefault();
        focusNodeAtIndex(idx + 1);
      }
      return;
    }
    if (e.key === "ArrowUp") {
      if (idx > 0) {
        e.preventDefault();
        focusNodeAtIndex(idx - 1);
      }
      return;
    }
    if (e.key === "Home") {
      if (nodes.length > 0) {
        e.preventDefault();
        focusNodeAtIndex(0);
      }
      return;
    }
    if (e.key === "End") {
      if (nodes.length > 0) {
        e.preventDefault();
        focusNodeAtIndex(nodes.length - 1);
      }
      return;
    }
    if (e.key === "ArrowRight" && node.kind === "dir") {
      e.preventDefault();
      if (!node.open) {
        onToggle(node.compact.chain, node.ancestors);
      } else if (nodes[idx + 1] && nodes[idx + 1]!.depth > node.depth) {
        focusNodeAtIndex(idx + 1);
      }
      return;
    }
    if (e.key === "ArrowLeft") {
      if (node.kind === "dir" && node.open) {
        e.preventDefault();
        onToggle(node.compact.chain, node.ancestors);
        return;
      }
      if (node.depth > 0) {
        for (let i = idx - 1; i >= 0; i -= 1) {
          const cand = nodes[i];
          if (cand && cand.kind === "dir" && cand.depth < node.depth) {
            e.preventDefault();
            focusNodeAtIndex(i);
            return;
          }
        }
      }
    }
  };

  useEffect(() => {
    if (!isVisible || !focusDir || focusIdx < 0) return;
    if (alignedTickRef.current === focusDir.tick) return;
    const scroller = scrollRef?.current;
    if (!scroller) return;
    const target = scroller.querySelector<HTMLElement>('[data-focus-dir="true"]');
    if (!target) return;
    const raf = window.requestAnimationFrame(() => {
      const scrollerRect = scroller.getBoundingClientRect();
      const targetRect = target.getBoundingClientRect();
      if (scrollerRect.height <= 0 || targetRect.height <= 0) return;
      alignedTickRef.current = focusDir.tick;
      const desiredOffset = focusIdx > 0 ? targetRect.height : 0;
      const delta = targetRect.top - scrollerRect.top - desiredOffset;
      if (Math.abs(delta) > 4) {
        scroller.scrollTop = Math.max(0, scroller.scrollTop + delta);
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [isVisible, focusDir, focusIdx, start, end, scrollRef]);

  useEffect(() => {
    if (!isVisible || focusDir || !activeRevealKey || activeIdx < 0) return;
    if (alignedActiveKeyRef.current === activeRevealKey) return;
    const scroller = scrollRef?.current;
    if (!scroller) return;
    const target = scroller.querySelector<HTMLElement>('[data-active-file="true"]');
    if (!target) return;
    const raf = window.requestAnimationFrame(() => {
      const scrollerRect = scroller.getBoundingClientRect();
      const targetRect = target.getBoundingClientRect();
      if (scrollerRect.height <= 0 || targetRect.height <= 0) return;
      alignedActiveKeyRef.current = activeRevealKey;
      if (targetRect.top >= scrollerRect.top && targetRect.bottom <= scrollerRect.bottom) return;
      const desired = Math.max(0, (scrollerRect.height - targetRect.height) / 3);
      scroller.scrollTop = Math.max(
        0,
        scroller.scrollTop + (targetRect.top - scrollerRect.top) - desired,
      );
    });
    return () => window.cancelAnimationFrame(raf);
  }, [isVisible, focusDir, activeRevealKey, activeIdx, start, end, scrollRef]);

  if (!rootEntries) {
    const failed = props.errors?.[""];
    if (failed) return <PaneError text={failed.text} onRetry={() => props.onMore?.("")} />;
    return loadingDir[""] ? <div className={chrome.paneEmpty}>正在加载目录…</div> : null;
  }
  if (nodes.length === 0) {
    return (
      <div className={chrome.paneEmpty}>{filter.dirtyOnly ? "暂无未提交改动" : "目录为空"}</div>
    );
  }

  const visible = virtualized ? nodes.slice(start, end + 1) : nodes;

  return (
    <div ref={treeRef} data-file-tree="" role="tree" aria-label="工作区文件树">
      {virtualized && topPx > 0 ? (
        <div ref={topSpacerRef} className={styles.virtualSpacer} />
      ) : null}
      {visible.map((node, sliceIdx) => {
        const nodeIdx = virtualized ? start + sliceIdx : sliceIdx;
        if (node.kind === "more")
          return (
            <button
              key={node.key}
              type="button"
              className={styles.row}
              data-depth={node.visualDepth}
              data-tree-key={node.key}
              disabled={loadingDir[node.rel]}
              onKeyDown={(e) => handleRowKeyDown(e, node, nodeIdx)}
              title={node.error}
              onClick={() => props.onMore?.(node.rel)}
            >
              {node.error ? (
                <>
                  <span className={styles.rowError} role="alert">
                    {node.error}
                  </span>
                  <span className={styles.rowRetry}>重试</span>
                </>
              ) : (
                "加载更多"
              )}
            </button>
          );
        if (node.kind === "dir") {
          const { compact, open, busy, statusTitle, depth, visualDepth, ancestors } = node;
          const isFocused = Boolean(
            focusDir && compact.chain.some((item) => item.path === focusDir.path),
          );
          const safeLabel = sanitizeBidiDisplay(compact.label);
          return (
            <div
              key={node.key}
              className={styles.rowWrap}
              data-focus={isFocused ? "true" : undefined}
              data-focus-dir={isFocused ? "true" : undefined}
            >
              <button
                type="button"
                role="treeitem"
                aria-level={depth + 1}
                className={styles.row}
                data-tree-row=""
                data-tree-key={node.key}
                aria-expanded={open}
                draggable
                data-depth={visualDepth > 0 ? visualDepth : undefined}
                data-git={compact.gitStatus || undefined}
                data-ignored={compact.gitIgnored ? "true" : undefined}
                title={
                  statusTitle
                    ? `${sanitizeBidiDisplay(compact.tail.path)} · ${statusTitle}`
                    : sanitizeBidiDisplay(compact.tail.path)
                }
                onClick={() => onToggle(compact.chain, ancestors)}
                onKeyDown={(e) => handleRowKeyDown(e, node, nodeIdx)}
                onDragStart={(e) => handleDragStart(e, compact.tail.path)}
                onContextMenu={(e) => handleCtx(e, compact.tail)}
              >
                <span className={styles.caret}>
                  <Icon name={open ? "chevD" : "chevR"} size={12} />
                </span>
                <span className={styles.fileIco}>
                  {icons ? (
                    open ? (
                      <icons.DefaultFolderOpenedIcon width={16} height={16} />
                    ) : (
                      <icons.FolderIcon folderName={compact.tail.name} width={16} height={16} />
                    )
                  ) : (
                    <Icon name="folder" size={14} />
                  )}
                </span>
                <span className={styles.name}>
                  <bdi>{safeLabel}</bdi>
                </span>
                {busy ? (
                  <span className={styles.size}>…</span>
                ) : compact.gitStatus ? (
                  <span
                    className={styles.gitDot}
                    data-git={compact.gitStatus}
                    title={statusTitle}
                    aria-label={statusTitle}
                  />
                ) : null}
              </button>
              <button
                type="button"
                className={styles.refBtn}
                title="引用目录到输入框"
                aria-label={`引用目录 ${sanitizeBidiDisplay(compact.tail.path)}`}
                onClick={() => onInsert(compact.tail.path)}
              >
                <Icon name="inter" size={11} />
              </button>
            </div>
          );
        }

        const { entry, statusTitle, depth, visualDepth } = node;
        const safeName = sanitizeBidiDisplay(entry.name);
        const isActiveFile = Boolean(activePathNorm && entry.path === activePathNorm);
        return (
          <div
            key={node.key}
            className={styles.rowWrap}
            data-active={isActiveFile ? "true" : undefined}
            data-active-file={isActiveFile ? "true" : undefined}
          >
            <button
              type="button"
              role="treeitem"
              aria-level={depth + 1}
              aria-selected={isActiveFile || undefined}
              className={styles.row}
              data-tree-row=""
              data-tree-key={node.key}
              draggable
              data-depth={visualDepth > 0 ? visualDepth : undefined}
              data-git={entry.git_status || undefined}
              data-ignored={entry.git_ignored ? "true" : undefined}
              title={
                statusTitle
                  ? `${sanitizeBidiDisplay(entry.path)} · ${statusTitle}`
                  : sanitizeBidiDisplay(entry.path)
              }
              onClick={() => onOpen(entry)}
              onKeyDown={(e) => handleRowKeyDown(e, node, nodeIdx)}
              onDragStart={(e) => handleDragStart(e, entry.path)}
              onContextMenu={(e) => handleCtx(e, entry)}
            >
              <span className={styles.caret} />
              <span className={styles.fileIco}>
                {icons ? (
                  <icons.FileIcon fileName={entry.name} autoAssign width={16} height={16} />
                ) : null}
              </span>
              <span className={styles.name}>
                <bdi>{safeName}</bdi>
              </span>
              <span className={styles.size}>{formatBytes(entry.size)}</span>
              {entry.git_status ? (
                <span
                  className={styles.gitBadge}
                  data-git={entry.git_status}
                  title={statusTitle}
                  aria-label={statusTitle}
                >
                  {entry.git_status}
                </span>
              ) : null}
            </button>
            <button
              type="button"
              className={styles.refBtn}
              title="插入路径到输入框"
              aria-label={`插入路径 ${sanitizeBidiDisplay(entry.path)}`}
              onClick={() => onInsert(entry.path)}
            >
              <Icon name="inter" size={11} />
            </button>
          </div>
        );
      })}
      {virtualized && bottomPx > 0 ? (
        <div ref={bottomSpacerRef} className={styles.virtualSpacer} />
      ) : null}
    </div>
  );
});
