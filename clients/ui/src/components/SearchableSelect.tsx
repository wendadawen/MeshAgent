// 纯展示可搜索下拉选择器：支持分组、多关键词模糊筛选与键盘上下选择。

import { useEffect, useId, useMemo, useRef, useState } from "react";
import { Icon, type IconName } from "./Icon";
import { isNativeImeEvent, useCompositionGuard } from "./keys";
import {
  MenuTitle,
  Popover,
  registerEscapeHandler,
  suppressNextClick,
  useDismissOnObscured,
} from "./overlays";
import layout from "./layout.module.css";
import styles from "./SearchableSelect.module.css";

interface SelectOption {
  value: string;
  label: string;
  meta?: string;
  keywords?: string;
}

export interface SelectGroup {
  label?: string;
  options: SelectOption[];
}

export function SearchableSelect(props: {
  value: string;
  groups: SelectGroup[];
  onChange?: (value: string) => void;
  placeholder?: string;
  searchPlaceholder?: string;
  emptyText?: string;
  title?: string;
  sheetTitle?: string;
  icon?: IconName;
  wide?: boolean;
  wrapOptions?: boolean;
  disabled?: boolean;
}) {
  const {
    value,
    groups,
    onChange,
    placeholder = "请选择",
    searchPlaceholder = "搜索…",
    emptyText = "无匹配项",
    title,
    sheetTitle,
    icon,
    wide,
    wrapOptions,
    disabled,
  } = props;

  const baseId = useId();
  const listId = `${baseId}-listbox`;
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  const wrapRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const injectedTabIndexRef = useRef<{ el: HTMLElement; onBlur: () => void } | null>(null);
  const ime = useCompositionGuard();

  const restoreInjectedTabIndex = () => {
    const entry = injectedTabIndexRef.current;
    if (!entry) return;
    injectedTabIndexRef.current = null;
    entry.el.removeEventListener("blur", entry.onBlur);
    entry.el.removeAttribute("tabindex");
  };

  useEffect(() => restoreInjectedTabIndex, []);

  useEffect(() => {
    if (open && injectedTabIndexRef.current) {
      if (document.activeElement !== injectedTabIndexRef.current.el) {
        restoreInjectedTabIndex();
      }
    }
    if (disabled && open) {
      const hadFocus = Boolean(contentRef.current?.contains(document.activeElement));
      setOpen(false);
      if (hadFocus) {
        const fallback = wrapRef.current?.closest<HTMLElement>(
          '[role="dialog"], main, [tabindex="-1"], section, form',
        );
        if (fallback) {
          if (!fallback.hasAttribute("tabindex")) {
            restoreInjectedTabIndex();
            const onBlur = () => {
              if (injectedTabIndexRef.current?.el === fallback) restoreInjectedTabIndex();
            };
            fallback.setAttribute("tabindex", "-1");
            fallback.addEventListener("blur", onBlur, { once: true });
            injectedTabIndexRef.current = { el: fallback, onBlur };
          }
          fallback.focus({ preventScroll: true });
          if (document.activeElement !== fallback) restoreInjectedTabIndex();
        }
      }
    }
  }, [disabled, open]);

  const allOptions = useMemo(() => groups.flatMap((g) => g.options), [groups]);
  const selectedOption = allOptions.find((o) => o.value === value) ?? null;

  const filteredGroups = useMemo(() => {
    const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (tokens.length === 0) return groups.filter((g) => g.options.length > 0);
    return groups
      .map((g) => ({
        label: g.label,
        options: g.options.filter((o) => {
          const hay = `${o.label} ${o.value} ${o.keywords ?? ""}`.toLowerCase();
          return tokens.every((tok) => hay.includes(tok));
        }),
      }))
      .filter((g) => g.options.length > 0);
  }, [groups, query]);

  const flatOptions = useMemo(() => filteredGroups.flatMap((g) => g.options), [filteredGroups]);
  const currentIdx =
    flatOptions.length === 0 ? 0 : Math.max(0, Math.min(activeIdx, flatOptions.length - 1));
  const currentIdxRef = useRef(currentIdx);
  currentIdxRef.current = currentIdx;
  const activeOptionId = flatOptions.length > 0 ? `${baseId}-opt-${currentIdx}` : undefined;

  useEffect(() => {
    if (flatOptions.length === 0) {
      if (activeIdx !== 0) setActiveIdx(0);
      return;
    }
    if (activeIdx >= flatOptions.length) {
      setActiveIdx(flatOptions.length - 1);
    }
  }, [flatOptions.length, activeIdx]);

  useDismissOnObscured(wrapRef, contentRef, open, () => setOpen(false));

  useEffect(() => {
    if (!open) return;
    const isCoarsePointer =
      typeof window.matchMedia === "function" && window.matchMedia("(pointer: coarse)").matches;
    const scrollSelectedIntoView = () => {
      listRef.current
        ?.querySelectorAll<HTMLElement>("[role='option']")
        [currentIdxRef.current]?.scrollIntoView?.({ block: "nearest" });
    };
    const raf = isCoarsePointer
      ? 0
      : window.requestAnimationFrame(() => {
          inputRef.current?.focus({ preventScroll: true });
          scrollSelectedIntoView();
        });
    if (isCoarsePointer) scrollSelectedIntoView();
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target;
      if (!(target instanceof Node)) return;
      if (wrapRef.current?.contains(target) || contentRef.current?.contains(target)) return;
      if (
        target instanceof Element &&
        contentRef.current?.closest("[data-mesh-popover]")?.contains(target)
      ) {
        return;
      }
      suppressNextClick(e);
      setOpen(false);
    };
    const offEscape = registerEscapeHandler(() => {
      setOpen(false);
      triggerRef.current?.focus({ preventScroll: true });
      return true;
    }, 2);
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => {
      if (raf) window.cancelAnimationFrame(raf);
      offEscape();
      document.removeEventListener("pointerdown", onPointerDown, true);
    };
  }, [open]);

  const toggleOpen = () => {
    setOpen((prev) => {
      if (!prev) {
        setQuery("");
        const hit = allOptions.findIndex((o) => o.value === value);
        setActiveIdx(hit >= 0 ? hit : 0);
      }
      return !prev;
    });
  };

  const commit = (val: string) => {
    setOpen(false);
    triggerRef.current?.focus({ preventScroll: true });
    if (val !== value) onChange?.(val);
  };

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (ime.shouldIgnoreKeyDown(e)) {
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
      }
      return;
    }
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      setOpen(false);
      triggerRef.current?.focus({ preventScroll: true });
      return;
    }
    if (e.key === "Tab") {
      // 关闭弹层并将焦点归还触发器；位于模态框内时阻止默认移动以防焦点陷阱误跳至弹窗首按钮。
      if (wrapRef.current?.closest('[role="dialog"]')) {
        e.preventDefault();
      }
      triggerRef.current?.focus({ preventScroll: true });
      setOpen(false);
      return;
    }
    if (flatOptions.length === 0) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const next =
        (currentIdx + (e.key === "ArrowDown" ? 1 : -1) + flatOptions.length) % flatOptions.length;
      setActiveIdx(next);
      listRef.current
        ?.querySelectorAll("[role='option']")
        [next]?.scrollIntoView?.({ block: "nearest" });
    } else if ((e.key === "Home" || e.key === "End") && e.target !== inputRef.current) {
      e.preventDefault();
      const next = e.key === "Home" ? 0 : flatOptions.length - 1;
      setActiveIdx(next);
      listRef.current
        ?.querySelectorAll("[role='option']")
        [next]?.scrollIntoView?.({ block: "nearest" });
    } else if (e.key === "Enter") {
      // 聚焦清空按钮等非选项按钮时放行其原生点击，不劫持误提交高亮选项。
      if (
        e.target instanceof HTMLButtonElement &&
        e.target !== triggerRef.current &&
        e.target.getAttribute("role") !== "option"
      ) {
        return;
      }
      const target = flatOptions[currentIdx];
      if (target) {
        e.preventDefault();
        commit(target.value);
      }
    }
  };

  const handlePopHostKeyRef = useRef<(e: globalThis.KeyboardEvent) => void>(() => undefined);
  handlePopHostKeyRef.current = (e: globalThis.KeyboardEvent) => {
    if (e.defaultPrevented || isNativeImeEvent(e)) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      setOpen(false);
      triggerRef.current?.focus({ preventScroll: true });
    } else if (e.key === "Tab") {
      if (wrapRef.current?.closest('[role="dialog"]')) e.preventDefault();
      triggerRef.current?.focus({ preventScroll: true });
      setOpen(false);
    } else if (flatOptions.length > 0 && (e.key === "ArrowDown" || e.key === "ArrowUp")) {
      e.preventDefault();
      const next =
        (currentIdx + (e.key === "ArrowDown" ? 1 : -1) + flatOptions.length) % flatOptions.length;
      setActiveIdx(next);
      listRef.current
        ?.querySelectorAll("[role='option']")
        [next]?.scrollIntoView?.({ block: "nearest" });
    } else if (flatOptions.length > 0 && (e.key === "Home" || e.key === "End")) {
      e.preventDefault();
      const next = e.key === "Home" ? 0 : flatOptions.length - 1;
      setActiveIdx(next);
      listRef.current
        ?.querySelectorAll("[role='option']")
        [next]?.scrollIntoView?.({ block: "nearest" });
    } else if (flatOptions.length > 0 && e.key === "Enter") {
      const target = flatOptions[currentIdx];
      if (target) {
        e.preventDefault();
        commit(target.value);
      }
    }
  };

  // 粗指针宽屏（asSheet=false）打开时不自动聚焦输入框，焦点停在 popRef，需在宿主页监听键盘。
  useEffect(() => {
    if (!open) return;
    const pop = contentRef.current;
    if (!pop) return;
    const onKey = (e: globalThis.KeyboardEvent) => {
      if (e.target === pop) handlePopHostKeyRef.current(e);
    };
    pop.addEventListener("keydown", onKey);
    return () => pop.removeEventListener("keydown", onKey);
  }, [open]);

  let flatCursor = 0;

  return (
    <div ref={wrapRef} className={wide ? `${styles.wrap} ${styles.wrapWide}` : styles.wrap}>
      <button
        ref={triggerRef}
        type="button"
        className={open ? `${styles.trigger} ${styles.triggerOpen}` : styles.trigger}
        disabled={disabled}
        title={title ?? selectedOption?.label}
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? listId : undefined}
        onClick={toggleOpen}
        onKeyDown={(e) => {
          if (disabled) return;
          if (open) {
            if (
              e.key === "ArrowDown" ||
              e.key === "ArrowUp" ||
              e.key === "Home" ||
              e.key === "End" ||
              e.key === "Enter" ||
              e.key === "Tab" ||
              e.key === "Escape"
            ) {
              handleKeyDown(e);
            }
          } else if (e.key === "ArrowDown" || e.key === "ArrowUp") {
            e.preventDefault();
            toggleOpen();
          }
        }}
      >
        {icon ? <Icon name={icon} size={13} className={styles.leadIcon} /> : null}
        <span className={layout.truncateFlex}>{selectedOption?.label ?? placeholder}</span>
        <Icon name="chevD" size={13} className={styles.chev} />
      </button>

      {open ? (
        <Popover
          placement="below-start"
          className={styles.pop}
          mobileSheet
          sheetTitle={sheetTitle ?? title ?? placeholder}
          contentRef={contentRef}
          onDismiss={() => setOpen(false)}
        >
          <div data-ss-pop="" className={styles.panel} onKeyDown={handleKeyDown}>
            <div className={styles.searchRow}>
              <Icon name="search" size={13} />
              <input
                ref={inputRef}
                role="combobox"
                aria-expanded={open}
                aria-controls={listId}
                aria-autocomplete="list"
                aria-activedescendant={activeOptionId}
                value={query}
                placeholder={searchPlaceholder}
                aria-label={searchPlaceholder}
                onChange={(e) => {
                  setQuery(e.target.value);
                  setActiveIdx(0);
                }}
                onCompositionStart={ime.onCompositionStart}
                onCompositionEnd={ime.onCompositionEnd}
              />
              {query ? (
                <>
                  <span className={styles.count}>{flatOptions.length}</span>
                  <button
                    type="button"
                    className={layout.clearIconBtn}
                    aria-label="清空搜索"
                    onClick={() => {
                      setQuery("");
                      setActiveIdx(0);
                      inputRef.current?.focus({ preventScroll: true });
                    }}
                  >
                    <Icon name="x" size={12} />
                  </button>
                </>
              ) : null}
            </div>

            <div ref={listRef} id={listId} className={styles.list} role="listbox">
              {filteredGroups.length === 0 ? (
                <div className={styles.empty}>{emptyText}</div>
              ) : (
                filteredGroups.map((g, gi) => (
                  <div key={`${gi}-${g.label ?? ""}`} className={styles.group}>
                    {g.label ? <MenuTitle>{g.label}</MenuTitle> : null}
                    {g.options.map((o) => {
                      const idx = flatCursor++;
                      const selected = o.value === value;
                      return (
                        <button
                          key={`${gi}-${o.value}`}
                          id={`${baseId}-opt-${idx}`}
                          type="button"
                          role="option"
                          aria-selected={selected}
                          className={[
                            styles.opt,
                            idx === currentIdx ? styles.optActive : "",
                            selected ? styles.optSelected : "",
                          ]
                            .filter(Boolean)
                            .join(" ")}
                          title={o.label}
                          onMouseEnter={() => setActiveIdx(idx)}
                          onClick={() => commit(o.value)}
                        >
                          <span className={wrapOptions ? styles.optWrapLabel : layout.truncateFlex}>
                            {o.label}
                          </span>
                          {o.meta ? <span className={styles.optMeta}>{o.meta}</span> : null}
                          <span className={styles.optCheck}>
                            {selected ? <Icon name="check" size={13} /> : null}
                          </span>
                        </button>
                      );
                    })}
                  </div>
                ))
              )}
            </div>
          </div>
        </Popover>
      ) : null}
    </div>
  );
}
