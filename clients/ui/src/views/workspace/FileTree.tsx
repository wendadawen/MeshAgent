// 已加载的目录树展示：扁平化节点 + 单 CSS 变量缩进引导线 + 超过 80 行固定行高虚拟滚动，文件图标按需懒加载。

import {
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
import { useVirtualWindow } from "../../components/useVirtualWindow";
import { formatBytes } from "../../state/format";
import { usePrefs } from "../../state/prefs";
import type { FileEntry } from "../../state/types";
import { FILE_MENTION_DRAG_MIME } from "../../state/ui";
import {
  filterVisibleEntries,
  formatFileMention,
  gitStatusTitle,
  resolveCompactFolderChain,
  useSymbolIcons,
  type FileTreeFilter,
} from "./filesTreeHelpers";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

type CompactFolderResult = ReturnType<typeof resolveCompactFolderChain>;

const VIRTUAL_THRESHOLD = 80;
const DESKTOP_ROW_HEIGHT = 28;
const MOBILE_ROW_HEIGHT = 36;
const TOUCH_ROW_QUERY = "(max-width: 959px), (hover: none), (pointer: coarse)";
const OVERSCAN_ROWS = 20;

function readFontScale(fallback: number): number {
  if (typeof document === "undefined" || typeof window === "undefined") return fallback;
  const raw = window.getComputedStyle(document.documentElement).getPropertyValue("--fz").trim();
  const parsed = Number.parseFloat(raw);
  return Number.isFinite(parsed) && parsed > 0 ? Math.min(3, Math.max(0.5, parsed)) : fallback;
}

function useTreeRowHeight(): number {
  const fontScalePref = usePrefs((s) => s.fontScale);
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

  return (touchRow ? MOBILE_ROW_HEIGHT : DESKTOP_ROW_HEIGHT) * readFontScale(fontScalePref);
}

type FlatTreeNode =
  | {
      kind: "dir";
      key: string;
      depth: number;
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
      entry: FileEntry;
      statusTitle: string;
    };

function flattenTree(
  tree: Record<string, FileEntry[]>,
  expanded: Record<string, boolean>,
  loadingDir: Record<string, boolean>,
  filter: FileTreeFilter,
): FlatTreeNode[] {
  const out: FlatTreeNode[] = [];
  const walk = (rel: string, depth: number, ancestors: Set<string>) => {
    if (ancestors.has(rel)) return;
    const rawEntries = tree[rel];
    if (!rawEntries) return;
    const entries = filterVisibleEntries(rawEntries, filter);
    const nextAncestors = new Set(ancestors);
    nextAncestors.add(rel);
    const clampedDepth = Math.min(depth, 8);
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
          depth: clampedDepth,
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
          depth: clampedDepth,
          entry,
          statusTitle: gitStatusTitle(entry),
        });
      }
    }
  };
  walk("", 0, new Set());
  return out;
}

export function FileTree(props: {
  tree: Record<string, FileEntry[]>;
  expanded: Record<string, boolean>;
  loadingDir: Record<string, boolean>;
  filter: FileTreeFilter;
  visible?: boolean;
  focusDir?: { path: string; tick: number } | null;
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
    onContextMenu(entry, e.clientX, e.clientY);
  };
  const rowHeight = useTreeRowHeight();
  const icons = useSymbolIcons();
  const rootEntries = tree[""];
  const nodes = useMemo(
    () => (rootEntries ? flattenTree(tree, expanded, loadingDir, filter) : []),
    [rootEntries, tree, expanded, loadingDir, filter],
  );
  const focusIdx = useMemo(() => {
    if (!focusDir) return -1;
    return nodes.findIndex(
      (node) =>
        node.kind === "dir" && node.compact.chain.some((item) => item.path === focusDir.path),
    );
  }, [nodes, focusDir]);
  const scrolledTickRef = useRef<number | null>(null);
  const alignedTickRef = useRef<number | null>(null);

  useLayoutEffect(() => {
    if (!isVisible || !focusDir || focusIdx < 0) return;
    if (scrolledTickRef.current === focusDir.tick) return;
    const scroller = scrollRef?.current;
    if (!scroller) return;
    scrolledTickRef.current = focusDir.tick;
    scroller.scrollTop = Math.max(0, (focusIdx - 1) * rowHeight);
  }, [isVisible, focusDir, focusIdx, rowHeight, scrollRef]);

  const { virtualized, start, end, topPx, bottomPx, topSpacerRef, bottomSpacerRef } =
    useVirtualWindow({
      count: nodes.length,
      rowHeight,
      threshold: VIRTUAL_THRESHOLD,
      overscan: OVERSCAN_ROWS,
      resolveScroller: () => scrollRef?.current ?? null,
      spacerCssVar: "--v-h",
      resetKey: `${isVisible ? 1 : 0}:${focusDir?.tick ?? 0}:${focusIdx}`,
    });

  useEffect(() => {
    if (!isVisible || !focusDir || focusIdx < 0) return;
    if (alignedTickRef.current === focusDir.tick) return;
    const scroller = scrollRef?.current;
    if (!scroller) return;
    const target = scroller.querySelector<HTMLElement>('[data-focus-dir="true"]');
    if (!target) return;
    alignedTickRef.current = focusDir.tick;
    const raf = window.requestAnimationFrame(() => {
      const scrollerRect = scroller.getBoundingClientRect();
      const targetRect = target.getBoundingClientRect();
      if (scrollerRect.height <= 0 || targetRect.height <= 0) return;
      const desiredOffset = focusIdx > 0 ? targetRect.height : 0;
      const delta = targetRect.top - scrollerRect.top - desiredOffset;
      if (Math.abs(delta) > 4) {
        scroller.scrollTop = Math.max(0, scroller.scrollTop + delta);
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [isVisible, focusDir, focusIdx, start, end, scrollRef]);

  if (!rootEntries) return null;
  if (nodes.length === 0) {
    return (
      <div className={chrome.paneEmpty}>{filter.dirtyOnly ? "暂无未提交改动" : "目录为空"}</div>
    );
  }

  const visible = virtualized ? nodes.slice(start, end + 1) : nodes;

  return (
    <>
      {virtualized && topPx > 0 ? (
        <div ref={topSpacerRef} className={styles.virtualSpacer} />
      ) : null}
      {visible.map((node) => {
        if (node.kind === "dir") {
          const { compact, open, busy, statusTitle, depth, ancestors } = node;
          const isFocused = Boolean(
            focusDir && compact.chain.some((item) => item.path === focusDir.path),
          );
          return (
            <div
              key={node.key}
              className={styles.rowWrap}
              data-focus={isFocused ? "true" : undefined}
              data-focus-dir={isFocused ? "true" : undefined}
            >
              <button
                type="button"
                className={styles.row}
                draggable
                data-depth={depth > 0 ? depth : undefined}
                data-git={compact.gitStatus || undefined}
                data-ignored={compact.gitIgnored ? "true" : undefined}
                title={statusTitle ? `${compact.tail.path} · ${statusTitle}` : compact.tail.path}
                onClick={() => onToggle(compact.chain, ancestors)}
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
                <span className={styles.name}>{compact.label}</span>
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
                aria-label={`引用目录 ${compact.tail.path}`}
                onClick={() => onInsert(compact.tail.path)}
              >
                <Icon name="inter" size={11} />
              </button>
            </div>
          );
        }

        const { entry, statusTitle, depth } = node;
        return (
          <div key={node.key} className={styles.rowWrap}>
            <button
              type="button"
              className={styles.row}
              draggable
              data-depth={depth > 0 ? depth : undefined}
              data-git={entry.git_status || undefined}
              data-ignored={entry.git_ignored ? "true" : undefined}
              title={statusTitle ? `${entry.path} · ${statusTitle}` : entry.path}
              onClick={() => onOpen(entry)}
              onDragStart={(e) => handleDragStart(e, entry.path)}
              onContextMenu={(e) => handleCtx(e, entry)}
            >
              <span className={styles.caret} />
              <span className={styles.fileIco}>
                {icons ? (
                  <icons.FileIcon fileName={entry.name} autoAssign width={16} height={16} />
                ) : null}
              </span>
              <span className={styles.name}>{entry.name}</span>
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
              aria-label={`插入路径 ${entry.path}`}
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
    </>
  );
}
