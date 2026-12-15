// 已加载的目录树展示：扁平化节点 + 单 CSS 变量缩进引导线 + 超过 80 行固定行高虚拟滚动，文件图标按需懒加载。

import { useEffect, useLayoutEffect, useMemo, useRef, useState, type RefObject } from "react";
import { Icon } from "../../components/Icon";
import { formatBytes } from "../../state/format";
import type { FileEntry } from "../../state/types";
import {
  filterVisibleEntries,
  gitStatusTitle,
  resolveCompactFolderChain,
  type FileTreeFilter,
} from "./filesTreeHelpers";
import { useSymbolIcons } from "./symbolIcons";
import styles from "./FilesTab.module.css";

type CompactFolderResult = ReturnType<typeof resolveCompactFolderChain>;

const VIRTUAL_THRESHOLD = 80;
const ROW_HEIGHT = 28;
const OVERSCAN_ROWS = 20;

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
  scrollRef?: RefObject<HTMLDivElement | null>;
  onToggle: (chain: FileEntry[], ancestors: Set<string>) => void;
  onOpen: (entry: FileEntry) => void;
  onInsert: (path: string) => void;
}) {
  const { tree, expanded, loadingDir, filter, scrollRef, onToggle, onOpen, onInsert } = props;
  const icons = useSymbolIcons();
  const rootEntries = tree[""];
  const nodes = useMemo(
    () => (rootEntries ? flattenTree(tree, expanded, loadingDir, filter) : []),
    [rootEntries, tree, expanded, loadingDir, filter],
  );
  const virtualized = nodes.length > VIRTUAL_THRESHOLD;
  const topSpacerRef = useRef<HTMLDivElement | null>(null);
  const bottomSpacerRef = useRef<HTMLDivElement | null>(null);
  const [win, setWin] = useState({
    start: 0,
    end: Math.min(nodes.length - 1, VIRTUAL_THRESHOLD - 1),
  });

  useEffect(() => {
    if (!virtualized || !scrollRef) return;
    const scroller = scrollRef.current;
    if (!scroller) return;
    let raf: number | null = null;
    const update = () => {
      const vh = scroller.clientHeight;
      if (vh <= 0) {
        setWin((prev) => {
          const end = Math.min(nodes.length - 1, VIRTUAL_THRESHOLD - 1);
          return prev.start === 0 && prev.end === end ? prev : { start: 0, end };
        });
        return;
      }
      const first = Math.floor(Math.max(0, scroller.scrollTop) / ROW_HEIGHT);
      const count = Math.ceil(vh / ROW_HEIGHT);
      const start = Math.max(0, first - OVERSCAN_ROWS);
      const end = Math.min(nodes.length - 1, first + count + OVERSCAN_ROWS);
      setWin((prev) => (prev.start === start && prev.end === end ? prev : { start, end }));
    };
    const onScroll = () => {
      if (raf !== null) return;
      raf = window.requestAnimationFrame(() => {
        raf = null;
        update();
      });
    };
    update();
    scroller.addEventListener("scroll", onScroll, { passive: true });
    window.addEventListener("resize", onScroll, { passive: true });
    return () => {
      scroller.removeEventListener("scroll", onScroll);
      window.removeEventListener("resize", onScroll);
      if (raf !== null) window.cancelAnimationFrame(raf);
    };
  }, [virtualized, nodes.length, scrollRef]);

  const safeStart = virtualized ? Math.min(win.start, Math.max(0, nodes.length - 1)) : 0;
  const safeEnd = virtualized
    ? Math.min(Math.max(safeStart, win.end), nodes.length - 1)
    : nodes.length - 1;
  const topPx = virtualized ? safeStart * ROW_HEIGHT : 0;
  const bottomPx = virtualized ? Math.max(0, (nodes.length - 1 - safeEnd) * ROW_HEIGHT) : 0;

  useLayoutEffect(() => {
    if (!virtualized) return;
    topSpacerRef.current?.style.setProperty("--v-h", `${topPx}px`);
    bottomSpacerRef.current?.style.setProperty("--v-h", `${bottomPx}px`);
  }, [virtualized, topPx, bottomPx]);

  if (!rootEntries) return null;
  if (nodes.length === 0) {
    return <div className={styles.empty}>{filter.dirtyOnly ? "暂无未提交改动" : "目录为空"}</div>;
  }

  const visible = virtualized ? nodes.slice(safeStart, safeEnd + 1) : nodes;

  return (
    <>
      {virtualized && topPx > 0 ? (
        <div ref={topSpacerRef} className={styles.virtualSpacer} />
      ) : null}
      {visible.map((node) => {
        if (node.kind === "dir") {
          const { compact, open, busy, statusTitle, depth, ancestors } = node;
          return (
            <div key={node.key}>
              <button
                type="button"
                className={styles.row}
                data-depth={depth > 0 ? depth : undefined}
                data-git={compact.gitStatus || undefined}
                data-ignored={compact.gitIgnored ? "true" : undefined}
                title={statusTitle ? `${compact.tail.path} · ${statusTitle}` : compact.tail.path}
                onClick={() => onToggle(compact.chain, ancestors)}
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
                    aria-label={statusTitle}
                  />
                ) : null}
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
              data-depth={depth > 0 ? depth : undefined}
              data-git={entry.git_status || undefined}
              data-ignored={entry.git_ignored ? "true" : undefined}
              title={statusTitle ? `${entry.path} · ${statusTitle}` : entry.path}
              onClick={() => onOpen(entry)}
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
