// 已加载的目录树展示：单子目录折叠、缩进引导与 Git 状态，异步读写由 FilesTab 负责；文件图标按需懒加载。
import { useEffect, useState, type ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { formatBytes } from "../../state/format";
import type { FileEntry } from "../../state/types";
import {
  filterVisibleEntries,
  gitStatusTitle,
  resolveCompactFolderChain,
  type FileTreeFilter,
} from "./filesTreeHelpers";
import styles from "./FilesTab.module.css";

type SymbolIconsMod = typeof import("@react-symbols/icons/utils");

let cachedSymbolIcons: SymbolIconsMod | null = null;
let loadingSymbolIcons: Promise<SymbolIconsMod> | null = null;

function useSymbolIcons(): SymbolIconsMod | null {
  const [mod, setMod] = useState<SymbolIconsMod | null>(cachedSymbolIcons);
  useEffect(() => {
    if (cachedSymbolIcons) {
      if (mod !== cachedSymbolIcons) setMod(cachedSymbolIcons);
      return;
    }
    let alive = true;
    loadingSymbolIcons ??= import("@react-symbols/icons/utils").then((m) => {
      cachedSymbolIcons = m;
      return m;
    });
    void loadingSymbolIcons.then(
      (m) => {
        if (alive) setMod(m);
      },
      () => {
        loadingSymbolIcons = null;
      },
    );
    return () => {
      alive = false;
    };
  }, [mod]);
  return mod;
}

export function FileTree(props: {
  tree: Record<string, FileEntry[]>;
  expanded: Record<string, boolean>;
  loadingDir: Record<string, boolean>;
  filter: FileTreeFilter;
  onToggle: (chain: FileEntry[], ancestors: Set<string>) => void;
  onOpen: (entry: FileEntry) => void;
  onInsert: (path: string) => void;
}) {
  const { tree, expanded, loadingDir, filter, onToggle, onOpen, onInsert } = props;
  const icons = useSymbolIcons();
  const renderNodes = (rel: string, depth: number, ancestors: Set<string>): ReactNode => {
    if (ancestors.has(rel)) return null;
    const rawEntries = tree[rel];
    if (!rawEntries) return null;
    const entries = filterVisibleEntries(rawEntries, filter);
    if (entries.length === 0 && depth === 0) {
      return <div className={styles.empty}>{filter.dirtyOnly ? "暂无未提交改动" : "目录为空"}</div>;
    }
    const nextAncestors = new Set(ancestors);
    nextAncestors.add(rel);
    const d = Math.min(depth, 8);
    const guides =
      d > 0
        ? Array.from({ length: d }, (_, idx) => (
            <span key={idx} className={styles.guide} aria-hidden="true" />
          ))
        : null;
    return entries.map((entry) => {
      if (entry.is_dir) {
        if (nextAncestors.has(entry.path)) return null;
        const compact = resolveCompactFolderChain(entry, tree, expanded, filter, nextAncestors);
        const open = Boolean(expanded[entry.path]);
        const busy = compact.chain.some((item) => Boolean(loadingDir[item.path]));
        const statusTitle = gitStatusTitle(compact.tail);
        const chainAncestors = new Set(nextAncestors);
        for (let i = 0; i < compact.chain.length - 1; i += 1) {
          chainAncestors.add(compact.chain[i]!.path);
        }
        return (
          <div key={entry.path}>
            <button
              type="button"
              className={styles.row}
              data-git={compact.gitStatus || undefined}
              data-ignored={compact.gitIgnored ? "true" : undefined}
              title={statusTitle ? `${compact.tail.path} · ${statusTitle}` : compact.tail.path}
              onClick={() => onToggle(compact.chain, nextAncestors)}
            >
              {guides}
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
            {open && !chainAncestors.has(compact.tail.path)
              ? renderNodes(compact.tail.path, depth + 1, chainAncestors)
              : null}
          </div>
        );
      }

      const statusTitle = gitStatusTitle(entry);
      return (
        <div key={entry.path} className={styles.rowWrap}>
          <button
            type="button"
            className={styles.row}
            data-git={entry.git_status || undefined}
            data-ignored={entry.git_ignored ? "true" : undefined}
            title={statusTitle ? `${entry.path} · ${statusTitle}` : entry.path}
            onClick={() => onOpen(entry)}
          >
            {guides}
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
    });
  };

  return renderNodes("", 0, new Set());
}
