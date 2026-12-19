// 工作区文件树右键菜单：通过 Portal 挂载到 document.body，随视口/滚动动态纠偏，支持完整键盘菜单导航与焦点归还。

import {
  memo,
  useEffect,
  useLayoutEffect,
  useRef,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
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
const MENU_ITEM_SELECTOR = '[role^="menuitem"]:not(:disabled)';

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
    const prevFocus = document.activeElement;
    const container = ref.current;
    if (container) {
      const firstItem = container.querySelector<HTMLElement>(MENU_ITEM_SELECTOR);
      (firstItem ?? container).focus({ preventScroll: true });
    }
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
      if (prevFocus instanceof HTMLElement && prevFocus.isConnected) {
        prevFocus.focus({ preventScroll: true });
      }
    };
  }, []);

  useLayoutEffect(() => {
    const place = () => {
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
    };

    place();
    const el = ref.current;
    const ro = typeof ResizeObserver !== "undefined" ? new ResizeObserver(place) : null;
    if (el && ro) ro.observe(el);
    let rafId = 0;
    const schedulePlace = (ev?: Event) => {
      if (ev && ref.current && ev.target instanceof Node && ref.current.contains(ev.target)) {
        return;
      }
      if (rafId) return;
      rafId = window.requestAnimationFrame(() => {
        rafId = 0;
        place();
      });
    };
    window.addEventListener("resize", schedulePlace);
    window.addEventListener("scroll", schedulePlace, { capture: true, passive: true });
    const vv = window.visualViewport;
    vv?.addEventListener("resize", schedulePlace);
    vv?.addEventListener("scroll", schedulePlace);
    return () => {
      if (rafId) window.cancelAnimationFrame(rafId);
      ro?.disconnect();
      window.removeEventListener("resize", schedulePlace);
      window.removeEventListener("scroll", schedulePlace, true);
      vv?.removeEventListener("resize", schedulePlace);
      vv?.removeEventListener("scroll", schedulePlace);
    };
  }, [menu.x, menu.y]);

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
      className={styles.menu}
      role="menu"
      aria-label="文件操作菜单"
      onKeyDown={handleKeyDown}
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
