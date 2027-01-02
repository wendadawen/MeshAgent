// Git 变更文件目录树渲染组件：未提交改动、分支总改动与提交详情共用，支持按目录折叠、大列表默认收起与一键全部折叠/展开。

import { useCallback, useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, Tag } from "../../components/controls";
import { openWorkspaceFile } from "../../state/ui";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { gitStatusLabel, resolveGitTargetPath, sanitizeBidiDisplay } from "./filesTreeHelpers";
import { buildGitFileTree, collectGitTreeDirKeys, type GitFileTreeNode } from "./gitFileTree";
import styles from "./GitCommitDetail.module.css";

export const AUTO_COLLAPSE_FILE_THRESHOLD = 24;

export interface GitChangedFileItem {
  key: string;
  path: string;
  status: string;
  staged?: boolean;
  additions?: number;
  deletions?: number;
  selected?: boolean;
  canOpenFile?: boolean;
  onSelect: () => void;
}

export interface GitFileList {
  tree: readonly GitFileTreeNode<GitChangedFileItem>[];
  collapsed: ReadonlySet<string>;
  toggleDir: (dirKey: string) => void;
  /** 没有目录时为 null，菜单据此不显示折叠项。 */
  toggleAll: (() => void) | null;
  allCollapsed: boolean;
}

/** 变更文件目录树与折叠态：文件多时首次默认收起全部目录，之后只听用户的。 */
export function useGitFileList(
  items: readonly GitChangedFileItem[],
  resetKey: string,
  autoCollapseThreshold = AUTO_COLLAPSE_FILE_THRESHOLD,
): GitFileList {
  const tree = useMemo(
    () =>
      buildGitFileTree(
        items,
        (item) => item.path,
        (item) => item.key,
      ),
    [items],
  );
  const dirKeys = useMemo(() => collectGitTreeDirKeys(tree), [tree]);
  const ready = dirKeys.length > 0;
  const initTag = `${resetKey}:${ready ? "1" : "0"}`;
  const initial = () =>
    ready && items.length >= autoCollapseThreshold ? new Set(dirKeys) : new Set<string>();
  const [state, setState] = useState<{ tag: string; collapsed: ReadonlySet<string> }>(() => ({
    tag: initTag,
    collapsed: initial(),
  }));
  const collapsed = state.tag === initTag ? state.collapsed : initial();
  if (state.tag !== initTag) setState({ tag: initTag, collapsed });

  const toggleDir = useCallback((dirKey: string) => {
    setState((prev) => {
      const next = new Set(prev.collapsed);
      if (!next.delete(dirKey)) next.add(dirKey);
      return { ...prev, collapsed: next };
    });
  }, []);
  const allCollapsed = ready && dirKeys.every((k) => collapsed.has(k));
  const toggleAll = useCallback(() => {
    setState((prev) => ({ ...prev, collapsed: allCollapsed ? new Set() : new Set(dirKeys) }));
  }, [allCollapsed, dirKeys]);

  return { tree, collapsed, toggleDir, toggleAll: ready ? toggleAll : null, allCollapsed };
}

export function GitChangedFileTree(props: {
  sessionId: string;
  list: GitFileList;
  repoPrefix?: string;
}) {
  const { sessionId, list, repoPrefix } = props;
  const { collapsed, toggleDir } = list;

  const renderNodes = (nodes: readonly GitFileTreeNode<GitChangedFileItem>[]) =>
    nodes.map((node) => {
      if (node.kind === "dir") {
        const isOpen = !collapsed.has(node.key);
        const safeDir = sanitizeBidiDisplay(node.label);
        return (
          <div key={`dir:${node.key}`} className={styles.dirNode}>
            <button
              type="button"
              className={styles.dirRow}
              aria-expanded={isOpen}
              title={sanitizeBidiDisplay(node.key)}
              onClick={() => toggleDir(node.key)}
            >
              <Icon name={isOpen ? "chevD" : "chevR"} size={11} className={styles.dirChev} />
              <Icon name="folder" size={13} className={styles.dirIcon} />
              <span className={styles.dirLabel}>
                <bdi>{safeDir}</bdi>
              </span>
              <span className={styles.dirCount}>{node.fileCount}</span>
            </button>
            {isOpen ? <div className={styles.dirChildren}>{renderNodes(node.children)}</div> : null}
          </div>
        );
      }

      const f = node.item;
      const safePath = sanitizeBidiDisplay(f.path);
      const safeName = sanitizeBidiDisplay(node.name);
      const hasStats = (f.additions ?? 0) > 0 || (f.deletions ?? 0) > 0;
      return (
        <div key={node.key} className={styles.fileRowWrap}>
          <button
            type="button"
            className={f.selected ? `${styles.fileRow} ${styles.fileRowOn}` : styles.fileRow}
            title={safePath}
            onClick={f.onSelect}
          >
            <span
              className={styles.fileStatus}
              data-st={f.status}
              title={gitStatusLabel(f.status, f.staged)}
              aria-label={gitStatusLabel(f.status, f.staged)}
            >
              {f.status}
            </span>
            <span className={styles.fileNameWrap}>
              <span className={styles.fileName}>
                <bdi>{safeName}</bdi>
              </span>
            </span>
            {f.staged ? <Tag accent>暂存</Tag> : null}
            {hasStats ? (
              <span className={styles.fileStat}>
                {(f.additions ?? 0) > 0 ? (
                  <span className={styles.statAdd}>+{f.additions}</span>
                ) : null}
                {(f.deletions ?? 0) > 0 ? (
                  <span className={styles.statDel}>-{f.deletions}</span>
                ) : null}
              </span>
            ) : null}
          </button>
          {f.canOpenFile !== false ? (
            <span className={styles.rowActions}>
              <IconButton
                size="sm"
                title="在文件面板打开"
                onClick={() =>
                  openWorkspaceFile(
                    sessionId,
                    repoPathToWorkspacePath(resolveGitTargetPath(f.path), repoPrefix),
                  )
                }
              >
                <Icon name="external" size={12} />
              </IconButton>
            </span>
          ) : null}
        </div>
      );
    });

  return <div className={styles.fileList}>{renderNodes(list.tree)}</div>;
}
