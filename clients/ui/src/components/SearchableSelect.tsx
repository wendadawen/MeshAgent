// 纯展示可搜索下拉选择器：支持分组、多关键词模糊筛选与键盘上下选择，超长列表（如 Git 分支/多模型）即搜即选。

import { useEffect, useId, useMemo, useRef, useState } from "react";
import { Icon, type IconName } from "./Icon";
import { isComposing, isNativeImeEvent } from "./keys";
import { MenuTitle, Popover } from "./overlays";
import styles from "./SearchableSelect.module.css";

export interface SelectOption {
  value: string;
  label: string;
  meta?: string;
  keywords?: string;
}

export interface SelectGroup {
  label?: string;
  options: SelectOption[];
}

function matchesTokens(option: SelectOption, tokens: string[]): boolean {
  if (tokens.length === 0) return true;
  const hay = `${option.label} ${option.value} ${option.keywords ?? ""}`.toLowerCase();
  return tokens.every((tok) => hay.includes(tok));
}

export function SearchableSelect(props: {
  value: string;
  groups: SelectGroup[];
  onChange?: (value: string) => void;
  placeholder?: string;
  searchPlaceholder?: string;
  /** 总选项数达到此阈值才显示搜索框（默认 0 始终显示；用于模型等短列表按需出现）。 */
  searchThreshold?: number;
  emptyText?: string;
  title?: string;
  icon?: IconName;
  wide?: boolean;
  disabled?: boolean;
  placement?: "below-start" | "below-end" | "above-start";
}) {
  const {
    value,
    groups,
    onChange,
    placeholder = "请选择",
    searchPlaceholder = "搜索…",
    searchThreshold = 0,
    emptyText = "无匹配项",
    title,
    icon,
    wide,
    disabled,
    placement = "below-start",
  } = props;

  const popId = useId();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  const wrapRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLInputElement>(null);
  const itemRefs = useRef<Map<number, HTMLButtonElement>>(new Map());

  const totalCount = useMemo(() => groups.reduce((acc, g) => acc + g.options.length, 0), [groups]);
  const showSearch = totalCount >= searchThreshold;

  const selectedOption = useMemo(() => {
    for (const g of groups) {
      const hit = g.options.find((o) => o.value === value);
      if (hit) return hit;
    }
    return null;
  }, [groups, value]);

  const filteredGroups = useMemo(() => {
    const tokens = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
    return groups
      .map((g) => ({
        label: g.label,
        options: g.options.filter((o) => matchesTokens(o, tokens)),
      }))
      .filter((g) => g.options.length > 0);
  }, [groups, query]);

  const flatOptions = useMemo(() => filteredGroups.flatMap((g) => g.options), [filteredGroups]);

  useEffect(() => {
    if (!open) return;
    setQuery("");
    const currentIdx = flatOptions.findIndex((o) => o.value === value);
    setActiveIdx(currentIdx >= 0 ? currentIdx : 0);
    const raf = window.requestAnimationFrame(() => {
      if (showSearch) inputRef.current?.focus();
    });
    return () => window.cancelAnimationFrame(raf);
    // 仅在打开瞬间复位搜索词并聚焦
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  useEffect(() => {
    setActiveIdx((idx) => (flatOptions.length === 0 ? 0 : Math.min(idx, flatOptions.length - 1)));
  }, [flatOptions.length]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target;
      if (!(target instanceof Node)) return;
      if (wrapRef.current?.contains(target)) return;
      const pop = document.querySelector(`[data-ss-pop="${CSS.escape(popId)}"]`);
      if (pop?.contains(target)) return;
      // 阻止点击穿透到外层 Dialog 遮罩导致整窗被关闭
      e.stopPropagation();
      setOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !isNativeImeEvent(e)) {
        e.preventDefault();
        e.stopPropagation();
        setOpen(false);
      }
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    document.addEventListener("keydown", onKeyDown, true);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown, true);
      document.removeEventListener("keydown", onKeyDown, true);
    };
  }, [open, popId]);

  const commit = (val: string) => {
    setOpen(false);
    if (val !== value) onChange?.(val);
  };

  const moveActive = (delta: number) => {
    if (flatOptions.length === 0) return;
    setActiveIdx((cur) => {
      const next = (cur + delta + flatOptions.length) % flatOptions.length;
      itemRefs.current.get(next)?.scrollIntoView?.({ block: "nearest" });
      return next;
    });
  };

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (isComposing(e)) return;
    if (e.key === "ArrowDown") {
      e.preventDefault();
      moveActive(1);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      moveActive(-1);
    } else if (e.key === "Enter") {
      const target = flatOptions[activeIdx];
      if (target) {
        e.preventDefault();
        commit(target.value);
      }
    }
  };

  let flatCursor = 0;

  return (
    <div ref={wrapRef} className={wide ? `${styles.wrap} ${styles.wrapWide}` : styles.wrap}>
      <button
        type="button"
        className={open ? `${styles.trigger} ${styles.triggerOpen}` : styles.trigger}
        disabled={disabled}
        title={title ?? selectedOption?.label}
        aria-haspopup="listbox"
        aria-expanded={open}
        onClick={() => setOpen((v) => !v)}
        onKeyDown={open && !showSearch ? handleKeyDown : undefined}
      >
        {icon ? <Icon name={icon} size={13} className={styles.leadIcon} /> : null}
        <span className={styles.triggerText}>{selectedOption?.label ?? placeholder}</span>
        <Icon name="chevD" size={13} className={styles.chev} />
      </button>

      {open ? (
        <Popover placement={placement} className={styles.pop}>
          <div data-ss-pop={popId} className={styles.panel} onKeyDown={handleKeyDown}>
            {showSearch ? (
              <div className={styles.searchRow}>
                <Icon name="search" size={13} />
                <input
                  ref={inputRef}
                  value={query}
                  placeholder={searchPlaceholder}
                  aria-label={searchPlaceholder}
                  onChange={(e) => {
                    setQuery(e.target.value);
                    setActiveIdx(0);
                  }}
                />
                {query ? (
                  <>
                    <span className={styles.count}>{flatOptions.length}</span>
                    <button
                      type="button"
                      className={styles.clearBtn}
                      aria-label="清空搜索"
                      onClick={() => {
                        setQuery("");
                        setActiveIdx(0);
                        inputRef.current?.focus();
                      }}
                    >
                      <Icon name="x" size={12} />
                    </button>
                  </>
                ) : null}
              </div>
            ) : null}

            <div className={styles.list} role="listbox">
              {filteredGroups.length === 0 ? (
                <div className={styles.empty}>{emptyText}</div>
              ) : (
                filteredGroups.map((g, gi) => (
                  <div key={g.label ?? `g-${gi}`} className={styles.group}>
                    {g.label ? <MenuTitle>{g.label}</MenuTitle> : null}
                    {g.options.map((o) => {
                      const idx = flatCursor;
                      flatCursor += 1;
                      const selected = o.value === value;
                      const active = idx === activeIdx;
                      return (
                        <button
                          key={`${g.label ?? gi}-${o.value}`}
                          ref={(el) => {
                            if (el) itemRefs.current.set(idx, el);
                            else itemRefs.current.delete(idx);
                          }}
                          type="button"
                          role="option"
                          aria-selected={selected}
                          className={[
                            styles.opt,
                            active ? styles.optActive : "",
                            selected ? styles.optSelected : "",
                          ]
                            .filter(Boolean)
                            .join(" ")}
                          title={o.label}
                          onMouseEnter={() => setActiveIdx(idx)}
                          onClick={() => commit(o.value)}
                        >
                          <span className={styles.optLabel}>{o.label}</span>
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
