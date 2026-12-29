// 工作区文件树右键菜单：通过 Portal 挂载到 document.body，随视口/滚动动态纠偏，支持完整键盘菜单导航与焦点归还。

import {
  memo,
  useCallback,
  useEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { createPortal } from "react-dom";
import { Icon } from "../../components/Icon";
import { IconButton } from "../../components/controls";
import {
  MenuItem,
  Popover,
  clampToViewport,
  getViewportRect,
  registerEscapeHandler,
  suppressNextClick,
  useDismissOnObscured,
  useViewportReposition,
} from "../../components/overlays";
import { BACK_PRIORITY, registerBackHandler } from "../../state/back";
import { canOpenWorkspaceEditor, openWorkspaceEditor } from "../../state/connection";
import { isOnThisMachine } from "../../state/localHub";
import { useMesh } from "../../state/store";
import type { FileEntry } from "../../state/types";
import { useDismiss } from "../hooks";
import styles from "./FilesTab.module.css";
import chrome from "./workspaceChrome.module.css";

export interface FileContextMenuState {
  entry: FileEntry;
  x: number;
  y: number;
}

const MENU_ITEM_SELECTOR = '[role^="menuitem"]:not(:disabled)';

export const FileContextMenu = memo(function FileContextMenu(props: {
  menu: FileContextMenuState;
  readOnly?: boolean;
  onClose: () => void;
  onCopyPath: (path: string) => void;
  onInsertRef: (path: string) => void;
  onViewDiff?: (entry: FileEntry) => void;
}) {
  const { menu, readOnly = false, onClose, onCopyPath, onInsertRef, onViewDiff } = props;
  const ref = useRef<HTMLDivElement | null>(null);
  const panelAnchorRef = useRef<HTMLElement | null>(null);
  if (!panelAnchorRef.current && typeof document !== "undefined") {
    const active = document.activeElement;
    panelAnchorRef.current =
      (active instanceof HTMLElement
        ? active.closest<HTMLElement>("[data-workspace-panel]")
        : null) ?? document.querySelector<HTMLElement>("[data-workspace-panel]");
  }
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  const skipFocusRestoreRef = useRef(false);

  useDismissOnObscured(panelAnchorRef.current ? panelAnchorRef : ref, ref, true, onClose);

  useEffect(() => {
    const prevFocus = document.activeElement;
    const container = ref.current;
    if (container) {
      const firstItem = container.querySelector<HTMLElement>(MENU_ITEM_SELECTOR);
      (firstItem ?? container).focus({ preventScroll: true });
    }
    const onPointerDown = (e: PointerEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node | null)) {
        skipFocusRestoreRef.current = true;
        suppressNextClick(e);
        closeRef.current();
      }
    };
    const offEscape = registerEscapeHandler(() => {
      closeRef.current();
      return true;
    }, 3);
    const offBack = registerBackHandler(() => {
      closeRef.current();
      return true;
    }, BACK_PRIORITY.overlay);
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => {
      offEscape();
      offBack();
      document.removeEventListener("pointerdown", onPointerDown, true);
      const activeEl = document.activeElement;
      const focusStillHere =
        activeEl === null || activeEl === document.body || Boolean(container?.contains(activeEl));
      if (
        !skipFocusRestoreRef.current &&
        focusStillHere &&
        prevFocus instanceof HTMLElement &&
        prevFocus.isConnected &&
        !prevFocus.closest("[inert]")
      ) {
        prevFocus.focus({ preventScroll: true });
      }
    };
  }, []);

  const place = useCallback(() => {
    const el = ref.current;
    if (!el) return;
    const { vx, vy, vw, vh } = getViewportRect();
    const w = el.offsetWidth || 192;
    const h = el.offsetHeight || 136;
    const safeX = Number.isFinite(menu.x) ? menu.x : vx + 8;
    const safeY = Number.isFinite(menu.y) ? menu.y : vy + 8;
    el.style.setProperty("--ctx-x", `${Math.round(clampToViewport(safeX, w, vx, vw))}px`);
    el.style.setProperty("--ctx-y", `${Math.round(clampToViewport(safeY, h, vy, vh))}px`);
  }, [menu.x, menu.y]);

  useViewportReposition(ref, place);

  const handleKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>) => {
    const container = ref.current;
    if (!container) return;
    if (e.key === "Tab") {
      e.preventDefault();
      closeRef.current();
      return;
    }
    const items = Array.from(container.querySelectorAll<HTMLElement>(MENU_ITEM_SELECTOR));
    if (items.length === 0) return;
    const curIdx = items.findIndex((item) => item === document.activeElement);
    let nextIdx: number | null = null;
    if (e.key === "ArrowDown") nextIdx = curIdx < 0 ? 0 : (curIdx + 1) % items.length;
    else if (e.key === "ArrowUp")
      nextIdx = curIdx < 0 ? items.length - 1 : (curIdx - 1 + items.length) % items.length;
    else if (e.key === "Home") nextIdx = 0;
    else if (e.key === "End") nextIdx = items.length - 1;
    if (nextIdx === null) return;
    e.preventDefault();
    items[nextIdx]?.focus({ preventScroll: true });
  };

  const { entry } = menu;
  const canDiff = !entry.is_dir && Boolean(entry.git_status) && Boolean(onViewDiff);

  return createPortal(
    <div
      ref={ref}
      tabIndex={-1}
      data-mesh-popover=""
      className={chrome.contextMenu}
      role="menu"
      aria-label="文件操作菜单"
      onKeyDown={handleKeyDown}
    >
      <MenuItem
        icon="inter"
        label={entry.is_dir ? "引用目录到输入框" : "引用文件到输入框"}
        disabled={readOnly}
        onClick={() => {
          if (readOnly) return;
          skipFocusRestoreRef.current = true;
          onInsertRef(entry.path);
          onClose();
        }}
      />
      <MenuItem
        icon="copy"
        label="复制相对路径"
        onClick={() => {
          onCopyPath(entry.path);
          onClose();
        }}
      />
      {canDiff && onViewDiff ? (
        <MenuItem
          icon="branch"
          label="查看 Diff"
          onClick={() => {
            skipFocusRestoreRef.current = true;
            onViewDiff(entry);
            onClose();
          }}
        />
      ) : null}
    </div>,
    document.body,
  );
});

/** 目录树顶栏单入口 `···` 菜单：收纳改动筛选、隐藏文件、折叠全部、打开编辑器与刷新，避免多图标挤占顶栏。 */
export const FileTreeMoreMenu = memo(function FileTreeMoreMenu(props: {
  sessionId: string;
  hasCwd: boolean;
  active: boolean;
  dirtyOnly: boolean;
  showHidden: boolean;
  canCollapse: boolean;
  onToggleDirtyOnly: () => void;
  onToggleShowHidden: () => void;
  onCollapseAll: () => void;
  onRefresh: () => void;
}) {
  const [open, setOpen] = useState(false);
  const anchorRef = useRef<HTMLDivElement | null>(null);
  const close = useCallback(() => setOpen(false), []);
  useDismiss(anchorRef, open, close);

  useEffect(() => {
    if (!props.active) setOpen(false);
  }, [props.active]);

  const hub = useMesh((s) => s.hubs.find((item) => item.hubId === s.hubId));
  const canOpenEditor = Boolean(props.hasCwd && canOpenWorkspaceEditor() && isOnThisMachine(hub));

  return (
    <div className={styles.moreAnchor} ref={anchorRef}>
      <IconButton
        size="row"
        title="目录操作"
        aria-label="目录操作"
        aria-haspopup="menu"
        aria-expanded={open}
        active={open}
        onClick={() => setOpen((v) => !v)}
      >
        <Icon name="more" size={14} />
        {props.dirtyOnly ? <span className={styles.treeMoreDot} aria-hidden="true" /> : null}
      </IconButton>
      {open ? (
        <Popover placement="below-end" mobileSheet sheetTitle="目录操作" onDismiss={close}>
          <div role="menu" aria-label="目录操作">
            {props.hasCwd ? (
              <MenuItem
                icon="branch"
                label={props.dirtyOnly ? "显示全部文件" : "仅看 Git 改动"}
                onClick={() => {
                  close();
                  props.onToggleDirtyOnly();
                }}
              />
            ) : null}
            <MenuItem
              icon={props.showHidden ? "eyeOff" : "eye"}
              label={props.showHidden ? "隐藏点文件" : "显示隐藏文件"}
              onClick={() => {
                close();
                props.onToggleShowHidden();
              }}
            />
            {props.canCollapse ? (
              <MenuItem
                icon="collapseAll"
                label="折叠全部目录"
                onClick={() => {
                  close();
                  props.onCollapseAll();
                }}
              />
            ) : null}
            {canOpenEditor ? (
              <MenuItem
                icon="compose"
                label="在 VS Code 中打开"
                onClick={() => {
                  close();
                  void openWorkspaceEditor(props.sessionId);
                }}
              />
            ) : null}
            <MenuItem
              icon="refresh"
              label="刷新目录"
              onClick={() => {
                close();
                props.onRefresh();
              }}
            />
          </div>
        </Popover>
      ) : null}
    </div>
  );
});
