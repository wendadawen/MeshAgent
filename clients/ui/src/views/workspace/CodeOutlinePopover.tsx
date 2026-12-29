// 源码符号大纲弹层：桌面端为锚定 Popover，移动端自动升级为底部抽屉，支持筛选与键盘快速跳转。

import {
  memo,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type RefObject,
} from "react";
import { useCompositionGuard } from "../../components/keys";
import { Popover } from "../../components/overlays";
import type { OutlineSymbol, OutlineSymbolKind } from "../../lib/codeOutline";
import { useDismiss } from "../hooks";
import styles from "./CodeReader.module.css";

const KIND_BADGE: Record<OutlineSymbolKind, string> = {
  fn: "fn",
  class: "cls",
  type: "typ",
  module: "mod",
  const: "var",
  heading: "H",
};

const SEARCH_THRESHOLD = 8;

function findActiveSymbolLine(
  symbols: readonly OutlineSymbol[],
  activeLine: number | undefined,
): number | null {
  if (!activeLine || activeLine < 1 || symbols.length === 0) return null;
  let best: number | null = null;
  for (const sym of symbols) {
    if (sym.line <= activeLine) best = sym.line;
    else break;
  }
  return best;
}

export const CodeOutlinePopover = memo(function CodeOutlinePopover(props: {
  symbols: readonly OutlineSymbol[];
  activeLine?: number;
  open: boolean;
  onClose: () => void;
  onSelect: (line: number) => void;
  anchorRef: RefObject<HTMLDivElement | null>;
}) {
  const { symbols, activeLine, open, onClose, onSelect, anchorRef } = props;
  const [query, setQuery] = useState("");
  const [cursor, setCursor] = useState(0);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);
  const wasOpenRef = useRef(false);
  const pendingFocusRef = useRef<number | null>(null);
  const listboxId = useId();
  const ime = useCompositionGuard();

  useDismiss(anchorRef, open, onClose);

  const showSearch = symbols.length >= SEARCH_THRESHOLD;
  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return symbols;
    return symbols.filter(
      (sym) => sym.name.toLowerCase().includes(q) || Boolean(sym.detail?.toLowerCase().includes(q)),
    );
  }, [symbols, query]);

  const activeSymLine = useMemo(
    () => findActiveSymbolLine(symbols, activeLine),
    [symbols, activeLine],
  );

  useEffect(() => {
    if (!open) {
      wasOpenRef.current = false;
      pendingFocusRef.current = null;
      setQuery("");
      setCursor(0);
      return;
    }
    // 分离打开初始化与焦点 rAF 消费态：StrictMode 双执行取消首次 rAF 后仍会在次轮补发焦点；
    // 消费完成后打开期间 activeLine / symbols 引用变化不再重置 cursor 或抢焦。
    if (!wasOpenRef.current) {
      wasOpenRef.current = true;
      const idx =
        activeSymLine !== null ? symbols.findIndex((sym) => sym.line === activeSymLine) : 0;
      const initialIdx = idx >= 0 ? idx : 0;
      setCursor(initialIdx);
      pendingFocusRef.current = initialIdx;
    }
    const targetIdx = pendingFocusRef.current;
    if (targetIdx === null) return;
    const raf = window.requestAnimationFrame(() => {
      pendingFocusRef.current = null;
      if (showSearch) {
        inputRef.current?.focus({ preventScroll: true });
        return;
      }
      const targetOpt =
        listRef.current?.querySelector<HTMLButtonElement>(`[data-outline-idx="${targetIdx}"]`) ??
        listRef.current?.querySelector<HTMLButtonElement>('button[role="option"]');
      (targetOpt ?? listRef.current)?.focus({ preventScroll: true });
    });
    return () => window.cancelAnimationFrame(raf);
  }, [open, showSearch, activeSymLine, symbols]);

  useEffect(() => {
    if (cursor >= filtered.length) {
      setCursor(Math.max(0, filtered.length - 1));
    }
  }, [cursor, filtered.length]);

  useEffect(() => {
    if (!open || filtered.length === 0) return;
    const node = listRef.current?.querySelector<HTMLElement>(`[data-outline-idx="${cursor}"]`);
    node?.scrollIntoView?.({ block: "nearest" });
  }, [open, cursor, filtered.length]);

  if (!open) return null;

  const commit = (sym: OutlineSymbol | undefined) => {
    if (!sym) return;
    onSelect(sym.line);
    onClose();
  };

  const handleKeyDown = (e: ReactKeyboardEvent<HTMLElement>) => {
    if (ime.shouldIgnoreKeyDown(e) || filtered.length === 0) return;
    if (e.key === "ArrowDown") {
      e.preventDefault();
      setCursor((prev) => (prev + 1) % filtered.length);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setCursor((prev) => (prev - 1 + filtered.length) % filtered.length);
    } else if (e.key === "Home") {
      e.preventDefault();
      setCursor(0);
    } else if (e.key === "End") {
      e.preventDefault();
      setCursor(filtered.length - 1);
    } else if (e.key === "Enter") {
      e.preventDefault();
      commit(filtered[cursor]);
    }
  };

  const activeDescendantId = filtered[cursor] ? `${listboxId}-opt-${cursor}` : undefined;

  return (
    <Popover
      placement="below-end"
      mobileSheet
      sheetTitle="符号大纲"
      onDismiss={onClose}
      className={styles.outlinePop}
    >
      <div onKeyDown={handleKeyDown}>
        {showSearch ? (
          <div className={styles.outlineSearchWrap}>
            <input
              ref={inputRef}
              type="text"
              role="combobox"
              aria-expanded={open}
              aria-autocomplete="list"
              aria-controls={listboxId}
              aria-activedescendant={activeDescendantId}
              className={styles.outlineSearchInput}
              placeholder="筛选符号…"
              aria-label="筛选符号"
              value={query}
              onCompositionStart={ime.onCompositionStart}
              onCompositionEnd={ime.onCompositionEnd}
              onChange={(e) => {
                setQuery(e.target.value);
                setCursor(0);
              }}
            />
          </div>
        ) : null}
        <div
          ref={listRef}
          id={listboxId}
          tabIndex={-1}
          role="listbox"
          aria-label="符号大纲"
          className={styles.outlineList}
        >
          {filtered.length === 0 ? (
            <div className={styles.outlineEmpty}>无匹配符号</div>
          ) : (
            filtered.map((sym, idx) => {
              // 单选 listbox 严格仅允许唯一选项携带 aria-selected="true"。
              const isSelected = idx === cursor;
              const isActiveLine = query.trim() === "" && sym.line === activeSymLine;
              const cls =
                isSelected || isActiveLine
                  ? `${styles.outlineItem} ${styles.outlineItemActive}`
                  : styles.outlineItem;
              return (
                <button
                  key={`${sym.line}:${sym.kind}:${sym.name}`}
                  id={`${listboxId}-opt-${idx}`}
                  type="button"
                  role="option"
                  aria-selected={isSelected}
                  data-active-line={isActiveLine ? "true" : undefined}
                  data-outline-idx={idx}
                  data-depth={sym.depth}
                  className={cls}
                  onMouseEnter={() => setCursor(idx)}
                  onClick={() => commit(sym)}
                >
                  <span className={styles.outlineKind}>{KIND_BADGE[sym.kind]}</span>
                  <span
                    className={styles.outlineItemName}
                    title={sym.detail ? `${sym.name} · ${sym.detail}` : sym.name}
                  >
                    {sym.name}
                  </span>
                  <span className={styles.outlineLine}>L{sym.line}</span>
                </button>
              );
            })
          )}
        </div>
      </div>
    </Popover>
  );
});
