// 源码符号大纲弹层：桌面端为锚定 Popover，移动端自动升级为底部抽屉，支持筛选与键盘快速跳转。

import {
  memo,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type RefObject,
} from "react";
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
      setQuery("");
      setCursor(0);
      return;
    }
    const idx = activeSymLine !== null ? symbols.findIndex((sym) => sym.line === activeSymLine) : 0;
    setCursor(idx >= 0 ? idx : 0);
    if (showSearch) {
      window.requestAnimationFrame(() => inputRef.current?.focus({ preventScroll: true }));
    } else {
      window.requestAnimationFrame(() => listRef.current?.focus({ preventScroll: true }));
    }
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
    if (e.nativeEvent.isComposing || filtered.length === 0) return;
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
              className={styles.outlineSearchInput}
              placeholder="筛选符号…"
              aria-label="筛选符号"
              value={query}
              onChange={(e) => {
                setQuery(e.target.value);
                setCursor(0);
              }}
            />
          </div>
        ) : null}
        <div
          ref={listRef}
          tabIndex={-1}
          role="listbox"
          aria-label="符号大纲"
          className={styles.outlineList}
        >
          {filtered.length === 0 ? (
            <div className={styles.outlineEmpty}>无匹配符号</div>
          ) : (
            filtered.map((sym, idx) => {
              const isCurrent =
                idx === cursor || (query.trim() === "" && sym.line === activeSymLine);
              const cls = isCurrent
                ? `${styles.outlineItem} ${styles.outlineItemActive}`
                : styles.outlineItem;
              return (
                <button
                  key={`${sym.line}:${sym.kind}:${sym.name}`}
                  type="button"
                  role="option"
                  aria-selected={isCurrent}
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
