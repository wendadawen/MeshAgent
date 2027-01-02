// 已打开的文件：宽屏是一排标签（同名父目录消歧、Git 状态指示、中键关闭），窄屏是点文件名弹出的列表。

import { useCallback, useEffect, useMemo, useRef, useState, type MouseEvent } from "react";
import { Icon } from "../../components/Icon";
import { Popover } from "../../components/overlays";
import type { OpenFileTab } from "../../state/codeReader";
import { useDismiss } from "../hooks";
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

interface OpenFileTabsProps {
  tabs: readonly OpenFileTab[];
  activePath: string | null;
  inline?: boolean;
  onSelect: (path: string) => void;
  onClose: (path: string) => void;
}

export function OpenFileTabs(props: OpenFileTabsProps) {
  const { tabs, activePath, inline = false, onSelect, onClose } = props;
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
      className={inline ? `${styles.bar} ${styles.barInline}` : styles.bar}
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
              className={styles.tab}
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

/** 窄屏的当前文件名；打开了多个文件时点它列出全部，可切换或关闭。 */
export function OpenFileSwitcher(props: Omit<OpenFileTabsProps, "inline">) {
  const { tabs, activePath, onSelect, onClose } = props;
  const [open, setOpen] = useState(false);
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchorRef, open, close);
  const current = tabs.find((tab) => tab.path === activePath);
  const name = current ? sanitizeBidiDisplay(tabBaseName(current)) : "";

  return (
    <div ref={anchorRef} className={styles.switcher}>
      <button
        type="button"
        className={styles.switcherBtn}
        title={`已打开 ${tabs.length} 个文件`}
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
      >
        <bdi className={styles.switcherName}>{name}</bdi>
        <span className={styles.switcherCount}>{tabs.length}</span>
        <Icon name="chevD" size={12} />
      </button>
      {open ? (
        <Popover
          placement="below-start"
          mobileSheet
          sheetTitle={`已打开 ${tabs.length} 个文件`}
          onDismiss={close}
        >
          <div role="menu" aria-label="已打开的文件" className={styles.openList}>
            {tabs.map((tab) => {
              const safeName = sanitizeBidiDisplay(tabBaseName(tab));
              const dir = sanitizeBidiDisplay(parentSegments(tab.path).join("/"));
              return (
                <div
                  key={tab.path}
                  className={styles.openRow}
                  data-active={tab.path === activePath ? "true" : undefined}
                >
                  <button
                    type="button"
                    role="menuitem"
                    className={styles.openMain}
                    onClick={() => {
                      close();
                      onSelect(tab.path);
                    }}
                  >
                    <bdi className={styles.openName}>{safeName}</bdi>
                    {dir ? <bdi className={styles.openDir}>{dir}</bdi> : null}
                  </button>
                  <button
                    type="button"
                    className={styles.openClose}
                    title={`关闭 ${safeName}`}
                    aria-label={`关闭 ${safeName}`}
                    onClick={() => {
                      if (tabs.length <= 2) close();
                      onClose(tab.path);
                    }}
                  >
                    <Icon name="x" size={13} />
                  </button>
                </div>
              );
            })}
          </div>
        </Popover>
      ) : null}
    </div>
  );
}
