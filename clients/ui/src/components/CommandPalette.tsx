// 共享命令面板原语（供 QuickSwitcher 与 QuickFileOpen 共用）：统一 Portal 视口适配、焦点陷阱、浮层遮罩计数、IME Escape 保护与键盘导航。

import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Icon } from "./Icon";
import { useCompositionGuard } from "./keys";
import {
  registerEscapeHandler,
  useBackdropDismiss,
  useFocusTrap,
  useOverlayVisualViewport,
  useRegisterOverlayMask,
} from "./overlays";
import styles from "./CommandPalette.module.css";

export interface CommandPaletteProps<T> {
  open: boolean;
  query: string;
  onQueryChange: (query: string) => void;
  onClose: () => void;
  dialogLabel: string;
  inputLabel: string;
  inputPlaceholder: string;
  listboxLabel: string;
  items: readonly T[];
  getItemKey: (item: T) => string;
  onPick: (item: T) => void;
  renderItem: (item: T, idx: number, selected: boolean) => ReactNode;
  getDivider?: (item: T, idx: number, prev: T | undefined) => string | null;
  getItemDataAttrs?: (item: T) => Record<string, string | undefined>;
  emptyText: string;
  footerHint?: string | null;
  wide?: boolean;
  supportHomeEnd?: boolean;
  resetSignal?: string | null;
  shouldRestoreFocus?: () => boolean;
}

export function CommandPalette<T>(props: CommandPaletteProps<T>) {
  const {
    open,
    query,
    onQueryChange,
    onClose,
    dialogLabel,
    inputLabel,
    inputPlaceholder,
    listboxLabel,
    items,
    getItemKey,
    onPick,
    renderItem,
    getDivider,
    getItemDataAttrs,
    emptyText,
    footerHint,
    wide = false,
    supportHomeEnd = false,
    resetSignal,
    shouldRestoreFocus,
  } = props;

  const [activeIdx, setActiveIdx] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const ovlRef = useRef<HTMLDivElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const backdrop = useBackdropDismiss(() => onCloseRef.current());

  const listboxId = useId();
  const ime = useCompositionGuard();
  const safeIdx = items.length > 0 ? Math.min(activeIdx, items.length - 1) : 0;

  useEffect(() => {
    setActiveIdx((prev) => {
      const clamped = items.length > 0 ? Math.min(prev, items.length - 1) : 0;
      return clamped === prev ? prev : clamped;
    });
  }, [items.length]);

  useEffect(() => {
    setActiveIdx(0);
  }, [resetSignal]);

  useEffect(() => {
    if (!open) return;
    setActiveIdx(0);
    const raf = window.requestAnimationFrame(() =>
      inputRef.current?.focus({ preventScroll: true }),
    );
    const unregEsc = registerEscapeHandler(() => {
      onCloseRef.current();
      return true;
    }, 3);
    return () => {
      window.cancelAnimationFrame(raf);
      unregEsc();
    };
  }, [open, resetSignal]);

  useOverlayVisualViewport(ovlRef, open);
  useFocusTrap(panelRef, open, shouldRestoreFocus);
  useRegisterOverlayMask(open);

  useEffect(() => {
    if (!open || !listRef.current) return;
    const el = listRef.current.querySelector<HTMLElement>(`[data-idx="${safeIdx}"]`);
    el?.scrollIntoView?.({ block: "nearest" });
  }, [open, safeIdx]);

  if (!open) return null;

  return createPortal(
    <div ref={ovlRef} className={styles.ovl} {...backdrop}>
      <div
        ref={panelRef}
        tabIndex={-1}
        className={wide ? `${styles.panel} ${styles.panelWide}` : styles.panel}
        role="dialog"
        aria-modal="true"
        aria-label={dialogLabel}
      >
        <div className={styles.inputWrap}>
          <Icon name="search" size={16} />
          <input
            ref={inputRef}
            role="combobox"
            aria-expanded={true}
            aria-controls={listboxId}
            aria-autocomplete="list"
            aria-activedescendant={items[safeIdx] ? `${listboxId}-opt-${safeIdx}` : undefined}
            className={styles.input}
            value={query}
            placeholder={inputPlaceholder}
            autoComplete="off"
            aria-label={inputLabel}
            onChange={(e) => {
              onQueryChange(e.target.value);
              setActiveIdx(0);
            }}
            onCompositionStart={ime.onCompositionStart}
            onCompositionEnd={ime.onCompositionEnd}
            onKeyDown={(e) => {
              if (ime.shouldIgnoreKeyDown(e)) {
                if (e.key === "Escape") {
                  e.preventDefault();
                  e.stopPropagation();
                }
                return;
              }
              if (e.key === "ArrowDown") {
                e.preventDefault();
                if (items.length > 0) {
                  setActiveIdx((i) => (Math.min(i, items.length - 1) + 1) % items.length);
                }
              } else if (e.key === "ArrowUp") {
                e.preventDefault();
                if (items.length > 0) {
                  setActiveIdx(
                    (i) => (Math.min(i, items.length - 1) - 1 + items.length) % items.length,
                  );
                }
              } else if (supportHomeEnd && e.key === "Home") {
                e.preventDefault();
                if (items.length > 0) setActiveIdx(0);
              } else if (supportHomeEnd && e.key === "End") {
                e.preventDefault();
                if (items.length > 0) setActiveIdx(items.length - 1);
              } else if (e.key === "Enter") {
                e.preventDefault();
                const target = items[safeIdx];
                if (target) onPick(target);
              }
            }}
          />
          <span className={styles.hint}>Esc</span>
        </div>
        <div
          id={listboxId}
          ref={listRef}
          className={styles.list}
          role="listbox"
          aria-label={listboxLabel}
        >
          {items.length === 0 ? (
            <div className={styles.empty}>{emptyText}</div>
          ) : (
            items.map((item, idx) => {
              const selected = idx === safeIdx;
              const divider = getDivider?.(item, idx, idx > 0 ? items[idx - 1] : undefined) ?? null;
              const dataAttrs = getItemDataAttrs?.(item);
              return (
                <div key={getItemKey(item)}>
                  {divider ? <div className={styles.sec}>{divider}</div> : null}
                  <button
                    id={`${listboxId}-opt-${idx}`}
                    type="button"
                    role="option"
                    tabIndex={-1}
                    aria-selected={selected}
                    data-idx={idx}
                    {...dataAttrs}
                    className={selected ? `${styles.item} ${styles.itemActive}` : styles.item}
                    onMouseEnter={() => setActiveIdx(idx)}
                    onClick={() => onPick(item)}
                  >
                    {renderItem(item, idx, selected)}
                  </button>
                </div>
              );
            })
          )}
          {footerHint && items.length > 0 ? <div className={styles.sec}>{footerHint}</div> : null}
        </div>
      </div>
    </div>,
    document.body,
  );
}
