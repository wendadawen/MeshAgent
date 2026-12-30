// Git 变更文件目录树渲染组件：未提交改动、分支总改动与提交详情共用，支持按目录折叠与纵向导轨缩进。

import { useCallback, useMemo, useState } from "react";
import { Icon } from "../../components/Icon";
import { IconButton, Tag } from "../../components/controls";
import { openWorkspaceFile } from "../../state/ui";
import { repoPathToWorkspacePath } from "./fileReviewHelpers";
import { gitStatusLabel, resolveGitTargetPath, sanitizeBidiDisplay } from "./filesTreeHelpers";
import { buildGitFileTree, type GitFileTreeNode } from "./gitFileTree";
import detailStyles from "./GitCommitDetail.module.css";
import styles from "./GitChangedFileTree.module.css";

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

export function GitChangedFileTree(props: {
  sessionId: string;
  items: readonly GitChangedFileItem[];
  repoPrefix?: string;
}) {
  const { sessionId, items, repoPrefix } = props;
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(() => new Set());
  const tree = useMemo(
    () =>
      buildGitFileTree(
        items,
        (item) => item.path,
        (item) => item.key,
      ),
    [items],
  );

  const toggleDir = useCallback((dirKey: string) => {
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(dirKey)) next.delete(dirKey);
      else next.add(dirKey);
      return next;
    });
  }, []);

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
        <div key={node.key} className={detailStyles.fileRowWrap}>
          <button
            type="button"
            className={
              f.selected
                ? `${detailStyles.fileRow} ${detailStyles.fileRowOn}`
                : detailStyles.fileRow
            }
            title={safePath}
            onClick={f.onSelect}
          >
            <span
              className={detailStyles.fileStatus}
              data-st={f.status}
              title={gitStatusLabel(f.status, f.staged)}
              aria-label={gitStatusLabel(f.status, f.staged)}
            >
              {f.status}
            </span>
            <span className={detailStyles.fileNameWrap}>
              <span className={detailStyles.fileName}>
                <bdi>{safeName}</bdi>
              </span>
            </span>
            {f.staged ? <Tag accent>暂存</Tag> : null}
            {hasStats ? (
              <span className={detailStyles.fileStat}>
                {(f.additions ?? 0) > 0 ? (
                  <span className={detailStyles.statAdd}>+{f.additions}</span>
                ) : null}
                {(f.deletions ?? 0) > 0 ? (
                  <span className={detailStyles.statDel}>-{f.deletions}</span>
                ) : null}
              </span>
            ) : null}
          </button>
          {f.canOpenFile !== false ? (
            <span className={detailStyles.rowActions}>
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

  return <div className={detailStyles.fileList}>{renderNodes(tree)}</div>;
}
