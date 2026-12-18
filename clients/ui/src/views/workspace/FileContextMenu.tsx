// 工作区文件树右键菜单：复制相对路径、引用文件/目录到输入框、以及对已修改文件一键查看 Diff。

import { memo, useEffect, useRef } from "react";
import { MenuItem } from "../../components/overlays";
import type { FileEntry } from "../../state/types";
import styles from "./FileContextMenu.module.css";

export interface FileContextMenuState {
  entry: FileEntry;
  x: number;
  y: number;
}

export const FileContextMenu = memo(function FileContextMenu(props: {
  menu: FileContextMenuState;
  onClose: () => void;
  onCopyPath: (path: string) => void;
  onInsertRef: (path: string) => void;
  onViewDiff?: (entry: FileEntry) => void;
}) {
  const { menu, onClose, onCopyPath, onInsertRef, onViewDiff } = props;
  const ref = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    const onPointerDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node | null)) onClose();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") onClose();
    };
    window.addEventListener("mousedown", onPointerDown);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", onPointerDown);
      window.removeEventListener("keydown", onKey);
    };
  }, [onClose]);

  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const clampedX = Math.max(8, Math.min(menu.x, window.innerWidth - 200));
    const clampedY = Math.max(8, Math.min(menu.y, window.innerHeight - 160));
    el.style.setProperty("--ctx-x", `${clampedX}px`);
    el.style.setProperty("--ctx-y", `${clampedY}px`);
  }, [menu.x, menu.y]);

  const { entry } = menu;
  const canDiff = !entry.is_dir && Boolean(entry.git_status) && Boolean(onViewDiff);

  return (
    <div ref={ref} className={styles.menu} role="menu" aria-label="文件操作菜单">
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
    </div>
  );
});
