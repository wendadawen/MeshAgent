// 工作区文件树右键菜单：通过 Portal 挂载到 document.body，复制相对路径、引用文件/目录到输入框与查看 Diff。

import { memo, useEffect, useLayoutEffect, useRef } from "react";
import { createPortal } from "react-dom";
import { MenuItem, registerEscapeHandler, suppressNextClick } from "../../components/overlays";
import { registerBackHandler } from "../../state/back";
import type { FileEntry } from "../../state/types";
import styles from "./FileContextMenu.module.css";

export interface FileContextMenuState {
  entry: FileEntry;
  x: number;
  y: number;
}

const MENU_MARGIN = 8;

export const FileContextMenu = memo(function FileContextMenu(props: {
  menu: FileContextMenuState;
  onClose: () => void;
  onCopyPath: (path: string) => void;
  onInsertRef: (path: string) => void;
  onViewDiff?: (entry: FileEntry) => void;
}) {
  const { menu, onClose, onCopyPath, onInsertRef, onViewDiff } = props;
  const ref = useRef<HTMLDivElement | null>(null);
  const closeRef = useRef(onClose);
  closeRef.current = onClose;

  useEffect(() => {
    const onPointerDown = (e: PointerEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node | null)) {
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
    });
    document.addEventListener("pointerdown", onPointerDown);
    return () => {
      offEscape();
      offBack();
      document.removeEventListener("pointerdown", onPointerDown);
    };
  }, []);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const vv = window.visualViewport;
    const vx = vv?.offsetLeft ?? 0;
    const vy = vv?.offsetTop ?? 0;
    const vw = vv?.width ?? window.innerWidth;
    const vh = vv?.height ?? window.innerHeight;
    const w = el.offsetWidth || 192;
    const h = el.offsetHeight || 136;
    const clampedX = Math.max(vx + MENU_MARGIN, Math.min(menu.x, vx + vw - w - MENU_MARGIN));
    const clampedY = Math.max(vy + MENU_MARGIN, Math.min(menu.y, vy + vh - h - MENU_MARGIN));
    el.style.setProperty("--ctx-x", `${Math.round(clampedX)}px`);
    el.style.setProperty("--ctx-y", `${Math.round(clampedY)}px`);
  }, [menu.x, menu.y]);

  const { entry } = menu;
  const canDiff = !entry.is_dir && Boolean(entry.git_status) && Boolean(onViewDiff);

  return createPortal(
    <div
      ref={ref}
      data-mesh-popover=""
      className={styles.menu}
      role="menu"
      aria-label="文件操作菜单"
    >
      <MenuItem
        icon="inter"
        label={entry.is_dir ? "引用目录到输入框" : "引用文件到输入框"}
        onClick={() => {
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
            onViewDiff(entry);
            onClose();
          }}
        />
      ) : null}
    </div>,
    document.body,
  );
});
