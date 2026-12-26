// 自定义下拉选择器：桌面端为锚定浮层菜单，窄屏手机端自动升起全宽底部抽屉，彻底告别系统原生丑弹窗。

import {
  Fragment,
  useCallback,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { Icon } from "./Icon";
import {
  MenuTitle,
  Popover,
  registerEscapeHandler,
  suppressNextClick,
  useDismissOnObscured,
} from "./overlays";
import styles from "./Select.module.css";

interface SelectOption {
  value: string;
  label: string;
}

interface SelectGroup {
  label?: string;
  options: SelectOption[];
}

export function Select(props: {
  value: string;
  onChange?: (value: string) => void;
  groups: SelectGroup[];
  title?: string;
  disabled?: boolean;
}) {
  const { value, onChange, groups, title, disabled } = props;
  const [open, setOpen] = useState(false);
  const [activeIdx, setActiveIdx] = useState(0);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const optionRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const listId = useId();

  const flatOptions = useMemo(() => groups.flatMap((g) => g.options), [groups]);
  const selectedIndex = useMemo(
    () => flatOptions.findIndex((o) => o.value === value),
    [flatOptions, value],
  );
  const currentIdx =
    flatOptions.length === 0 ? 0 : Math.min(Math.max(0, activeIdx), flatOptions.length - 1);
  const activeOptionId = flatOptions.length > 0 ? `${listId}-opt-${currentIdx}` : undefined;

  const close = useCallback(() => setOpen(false), []);
  const closeAndFocusTrigger = useCallback(() => {
    setOpen(false);
    triggerRef.current?.focus({ preventScroll: true });
  }, []);

  const focusOption = useCallback((idx: number) => {
    const el = optionRefs.current[idx];
    el?.focus({ preventScroll: true });
    el?.scrollIntoView?.({ block: "nearest" });
  }, []);

  const moveActive = useCallback(
    (idx: number) => {
      setActiveIdx(idx);
      focusOption(idx);
    },
    [focusOption],
  );

  const openAt = useCallback(
    (idx?: number) => {
      const target = idx ?? (selectedIndex >= 0 ? selectedIndex : 0);
      setActiveIdx(target);
      setOpen(true);
    },
    [selectedIndex],
  );

  const commit = useCallback(
    (nextVal: string) => {
      setOpen(false);
      triggerRef.current?.focus({ preventScroll: true });
      if (nextVal !== value) onChange?.(nextVal);
    },
    [value, onChange],
  );

  const initialFocusIdxRef = useRef(0);
  initialFocusIdxRef.current = currentIdx;

  useDismissOnObscured(rootRef, contentRef, open, close);

  useEffect(() => {
    if (flatOptions.length === 0) {
      if (activeIdx !== 0) setActiveIdx(0);
      return;
    }
    if (activeIdx >= flatOptions.length) {
      setActiveIdx(flatOptions.length - 1);
    }
  }, [flatOptions.length, activeIdx]);

  useEffect(() => {
    if (!open) return;
    optionRefs.current.length = flatOptions.length;
    if (flatOptions.length === 0) return;
    const cur = document.activeElement;
    if (!contentRef.current?.contains(cur)) {
      focusOption(currentIdx);
    }
  }, [open, flatOptions, currentIdx, focusOption]);

  useEffect(() => {
    if (!open) return;
    focusOption(initialFocusIdxRef.current);
    const onDown = (e: PointerEvent) => {
      const target = e.target;
      if (!(target instanceof Node)) return;
      if (rootRef.current?.contains(target) || contentRef.current?.contains(target)) return;
      if (
        target instanceof Element &&
        contentRef.current?.closest("[data-mesh-popover]")?.contains(target)
      ) {
        return;
      }
      e.stopPropagation();
      suppressNextClick(e);
      close();
    };
    const offEscape = registerEscapeHandler(() => {
      closeAndFocusTrigger();
      return true;
    }, 2);
    document.addEventListener("pointerdown", onDown, true);
    return () => {
      offEscape();
      document.removeEventListener("pointerdown", onDown, true);
    };
  }, [open, close, closeAndFocusTrigger, focusOption]);

  useEffect(() => {
    if (disabled && open) {
      const hadFocus = Boolean(contentRef.current?.contains(document.activeElement));
      setOpen(false);
      if (hadFocus) {
        const fallback = rootRef.current?.closest<HTMLElement>(
          '[role="dialog"], main, [tabindex="-1"], section, form',
        );
        if (fallback) {
          if (!fallback.hasAttribute("tabindex")) fallback.setAttribute("tabindex", "-1");
          fallback.focus({ preventScroll: true });
        }
      }
    }
  }, [disabled, open]);

  const handleOpenKeyDownRef = useRef<(e: globalThis.KeyboardEvent) => void>(() => undefined);
  handleOpenKeyDownRef.current = (e: globalThis.KeyboardEvent) => {
    if (e.defaultPrevented) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      closeAndFocusTrigger();
      return;
    }
    if (e.key === "Tab") {
      if (rootRef.current?.closest('[role="dialog"]')) e.preventDefault();
      triggerRef.current?.focus({ preventScroll: true });
      setOpen(false);
      return;
    }
    if (flatOptions.length === 0) return;
    if (e.key === "ArrowDown") {
      e.preventDefault();
      moveActive((currentIdx + 1) % flatOptions.length);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      moveActive((currentIdx - 1 + flatOptions.length) % flatOptions.length);
    } else if (e.key === "Home") {
      e.preventDefault();
      moveActive(0);
    } else if (e.key === "End") {
      e.preventDefault();
      moveActive(flatOptions.length - 1);
    } else if (e.key === "Enter" || e.key === " ") {
      const target = flatOptions[currentIdx];
      if (target) {
        e.preventDefault();
        commit(target.value);
      }
    }
  };

  useEffect(() => {
    if (!open) return;
    const pop = contentRef.current;
    if (!pop) return;
    const onKey = (e: globalThis.KeyboardEvent) => handleOpenKeyDownRef.current(e);
    pop.addEventListener("keydown", onKey);
    return () => pop.removeEventListener("keydown", onKey);
  }, [open]);

  const handleOpenKeyDown = (e: ReactKeyboardEvent) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      closeAndFocusTrigger();
      return;
    }
    if (e.key === "Tab") {
      if (rootRef.current?.closest('[role="dialog"]')) e.preventDefault();
      triggerRef.current?.focus({ preventScroll: true });
      setOpen(false);
      return;
    }
    if (flatOptions.length === 0) return;
    if (e.key === "ArrowDown") {
      e.preventDefault();
      moveActive((currentIdx + 1) % flatOptions.length);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      moveActive((currentIdx - 1 + flatOptions.length) % flatOptions.length);
    } else if (e.key === "Home") {
      e.preventDefault();
      moveActive(0);
    } else if (e.key === "End") {
      e.preventDefault();
      moveActive(flatOptions.length - 1);
    } else if (e.key === "Enter" || e.key === " ") {
      const target = flatOptions[currentIdx];
      if (target) {
        e.preventDefault();
        commit(target.value);
      }
    }
  };

  const currentLabel = selectedIndex >= 0 ? (flatOptions[selectedIndex]?.label ?? value) : value;
  let flatCursor = 0;

  return (
    <div ref={rootRef} className={styles.selWrap}>
      <button
        ref={triggerRef}
        type="button"
        role="combobox"
        aria-expanded={open}
        aria-haspopup="listbox"
        aria-controls={open ? listId : undefined}
        aria-activedescendant={open ? activeOptionId : undefined}
        aria-label={title}
        title={title}
        disabled={disabled}
        className={styles.sel}
        onClick={() => {
          if (disabled) return;
          if (open) close();
          else openAt();
        }}
        onKeyDown={(e) => {
          if (disabled) return;
          if (open) {
            handleOpenKeyDown(e);
            return;
          }
          if (e.key === "ArrowDown") {
            e.preventDefault();
            openAt(selectedIndex >= 0 ? selectedIndex : 0);
          } else if (e.key === "ArrowUp") {
            e.preventDefault();
            openAt(selectedIndex >= 0 ? selectedIndex : Math.max(0, flatOptions.length - 1));
          } else if (e.key === "Home") {
            e.preventDefault();
            openAt(0);
          } else if (e.key === "End") {
            e.preventDefault();
            openAt(Math.max(0, flatOptions.length - 1));
          }
        }}
      >
        <span className={styles.selLabel}>{currentLabel}</span>
        <Icon name="chevD" size={13} className={styles.selChev} />
      </button>
      {open ? (
        <Popover
          placement="below-end"
          mobileSheet
          sheetTitle={title || "请选择"}
          onDismiss={closeAndFocusTrigger}
          contentRef={contentRef}
          className={styles.selMenu}
        >
          <div
            id={listId}
            role="listbox"
            data-ss-pop=""
            aria-label={title || "选项列表"}
            onKeyDown={handleOpenKeyDown}
          >
            {groups.map((g, gi) => (
              <Fragment key={`${gi}-${g.label ?? ""}`}>
                {g.label ? <MenuTitle>{g.label}</MenuTitle> : null}
                {g.options.map((opt) => {
                  const idx = flatCursor++;
                  const selected = opt.value === value;
                  const cls = [
                    styles.opt,
                    idx === currentIdx ? styles.optActive : "",
                    selected ? styles.optSelected : "",
                  ]
                    .filter(Boolean)
                    .join(" ");
                  return (
                    <button
                      key={`${gi}-${opt.value}`}
                      ref={(el) => {
                        optionRefs.current[idx] = el;
                      }}
                      id={`${listId}-opt-${idx}`}
                      type="button"
                      role="option"
                      tabIndex={idx === currentIdx ? 0 : -1}
                      aria-selected={selected}
                      className={cls}
                      onMouseEnter={() => setActiveIdx(idx)}
                      onClick={() => commit(opt.value)}
                    >
                      <span className={styles.optLabel}>{opt.label}</span>
                      <span className={styles.optCheck}>
                        {selected ? <Icon name="check" size={14} /> : null}
                      </span>
                    </button>
                  );
                })}
              </Fragment>
            ))}
          </div>
        </Popover>
      ) : null}
    </div>
  );
}
