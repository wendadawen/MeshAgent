// 多文件标签栏：展示当前会话已打开的文件标签（同名父目录消歧、Git 状态指示与单标签/中键关闭）。

import { useEffect, useMemo, useRef, type MouseEvent } from "react";
import { Icon } from "../../components/Icon";
import type { OpenFileTab } from "../../state/codeReader";
import { gitStatusLabel, sanitizeBidiDisplay, useSymbolIcons } from "./filesTreeHelpers";
import styles from "./OpenFileTabs.module.css";

function tabBaseName(tab: OpenFileTab): string {
  return tab.title || tab.path.split(/[/\\]/).pop() || tab.path;
}

function parentSegments(filePath: string): string[] {
  const normalized = filePath.replace(/\\/g, "/");
  const slash = normalized.lastIndexOf("/");
  if (slash <= 0) return [];
  return normalized.slice(0, slash).split("/").filter(Boolean);
}

/** 为同名文件计算最短可区分的父目录后缀，避免标签栏出现多个无法分辨的 `index.ts`。 */
export function computeTabParents(tabs: readonly OpenFileTab[]): Map<string, string> {
  const groups = new Map<string, OpenFileTab[]>();
  for (const tab of tabs) {
    const base = tabBaseName(tab);
    const list = groups.get(base);
    if (list) list.push(tab);
    else groups.set(base, [tab]);
  }
  const hints = new Map<string, string>();
  for (const group of groups.values()) {
    if (group.length < 2) continue;
    const maxDepth = Math.max(1, ...group.map((tab) => parentSegments(tab.path).length));
    let depth = 1;
    while (depth < maxDepth) {
      const seen = new Set<string>();
      let unique = true;
      for (const tab of group) {
        const segs = parentSegments(tab.path);
        const label = segs.length > 0 ? segs.slice(-depth).join("/") : ".";
        if (seen.has(label)) {
          unique = false;
          break;
        }
        seen.add(label);
      }
      if (unique) break;
      depth += 1;
    }
    for (const tab of group) {
      const segs = parentSegments(tab.path);
      hints.set(tab.path, segs.length > 0 ? segs.slice(-depth).join("/") : ".");
    }
  }
  return hints;
}

export interface OpenFileTabsProps {
  tabs: readonly OpenFileTab[];
  activePath: string | null;
  compact?: boolean;
  inline?: boolean;
  onSelect: (path: string) => void;
  onClose: (path: string) => void;
}

export function OpenFileTabs(props: OpenFileTabsProps) {
  const { tabs, activePath, compact = false, inline = false, onSelect, onClose } = props;
  const icons = useSymbolIcons();
  const activeRef = useRef<HTMLDivElement | null>(null);
  const parents = useMemo(() => computeTabParents(tabs), [tabs]);

  useEffect(() => {
    activeRef.current?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
  }, [activePath, tabs.length]);

  if (tabs.length === 0) return null;

  const handleMiddleDown = (e: MouseEvent<HTMLElement>) => {
    if (e.button === 1) e.preventDefault();
  };
  const handleAuxClick = (e: MouseEvent<HTMLElement>, path: string) => {
    if (e.button !== 1) return;
    e.preventDefault();
    onClose(path);
  };

  return (
    <div
      className={
        inline
          ? `${styles.bar} ${styles.barInline}`
          : compact
            ? `${styles.bar} ${styles.barCompact}`
            : styles.bar
      }
      data-open-file-tabs=""
    >
      <div className={styles.scroller} role="tablist" aria-label="已打开的文件">
        {tabs.map((tab) => {
          const isActive = tab.path === activePath;
          const baseName = tabBaseName(tab);
          const safeName = sanitizeBidiDisplay(baseName);
          const safePath = sanitizeBidiDisplay(tab.path);
          const parentHint = parents.get(tab.path);
          const safeParent = parentHint ? sanitizeBidiDisplay(parentHint) : "";
          const statusText = tab.gitStatus ? gitStatusLabel(tab.gitStatus, tab.gitStaged) : "";
          const tooltip = statusText ? `${safePath} · ${statusText}` : safePath;
          return (
            <div
              key={tab.path}
              ref={isActive ? activeRef : undefined}
              className={compact ? `${styles.tab} ${styles.tabCompact}` : styles.tab}
              data-active={isActive ? "true" : undefined}
              data-git={tab.gitStatus || undefined}
              onMouseDown={handleMiddleDown}
              onAuxClick={(e) => handleAuxClick(e, tab.path)}
            >
              <button
                type="button"
                role="tab"
                aria-selected={isActive}
                className={styles.tabMain}
                title={tooltip}
                onClick={() => onSelect(tab.path)}
              >
                <span className={styles.tabIcon}>
                  {icons ? (
                    <icons.FileIcon fileName={baseName} autoAssign width={14} height={14} />
                  ) : (
                    <Icon name="file" size={13} />
                  )}
                </span>
                <span className={styles.tabTitle}>
                  <bdi>{safeName}</bdi>
                </span>
                {safeParent ? (
                  <span className={styles.tabDir}>
                    <bdi>{safeParent}</bdi>
                  </span>
                ) : null}
                {tab.gitStatus ? (
                  <span
                    className={styles.gitDot}
                    data-git={tab.gitStatus}
                    aria-label={statusText}
                    title={statusText}
                  />
                ) : null}
              </button>
              <button
                type="button"
                className={styles.closeBtn}
                title={`关闭 ${safeName}`}
                aria-label={`关闭 ${safeName}`}
                onClick={(e) => {
                  e.stopPropagation();
                  onClose(tab.path);
                }}
              >
                <Icon name="x" size={12} />
              </button>
            </div>
          );
        })}
      </div>
    </div>
  );
}
