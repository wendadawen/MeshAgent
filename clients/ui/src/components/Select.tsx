// 自定义下拉选择器：桌面端为锚定浮层菜单，窄屏手机端自动升起全宽底部抽屉，彻底告别系统原生丑弹窗。

import { Fragment, useCallback, useEffect, useId, useRef, useState } from "react";
import { Icon } from "./Icon";
import { MenuItem, MenuTitle, Popover, registerEscapeHandler, suppressNextClick } from "./overlays";
import styles from "./Select.module.css";

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(" ");

export interface SelectOption {
  value: string;
  label: string;
}

export interface SelectGroup {
  label?: string;
  options: SelectOption[];
}

export function Select(props: {
  value: string;
  onChange?: (value: string) => void;
  groups: SelectGroup[];
  title?: string;
  wide?: boolean;
  disabled?: boolean;
}) {
  const { value, onChange, groups, title, wide, disabled } = props;
  const [open, setOpen] = useState(false);
  const rootRef = useRef<HTMLDivElement>(null);
  const listId = useId();
  const close = useCallback(() => setOpen(false), []);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: PointerEvent) => {
      const target = e.target as Node | null;
      if (!target) return;
      if (rootRef.current?.contains(target)) return;
      if (target instanceof Element && target.closest("[data-mesh-popover]")) return;
      suppressNextClick(e);
      close();
    };
    const offEscape = registerEscapeHandler(() => {
      close();
      return true;
    });
    document.addEventListener("pointerdown", onDown);
    return () => {
      offEscape();
      document.removeEventListener("pointerdown", onDown);
    };
  }, [open, close]);

  useEffect(() => {
    if (disabled && open) setOpen(false);
  }, [disabled, open]);

  let currentLabel = value;
  for (const g of groups) {
    const hit = g.options.find((o) => o.value === value);
    if (hit) {
      currentLabel = hit.label;
      break;
    }
  }

  return (
    <div ref={rootRef} className={cx(styles.selWrap, wide && styles.selWide)}>
      <button
        type="button"
        role="combobox"
        aria-expanded={open}
        aria-haspopup="listbox"
        aria-controls={open ? listId : undefined}
        aria-label={title}
        title={title}
        disabled={disabled}
        className={cx(styles.sel, wide && styles.selWide)}
        onClick={() => {
          if (!disabled) setOpen((v) => !v);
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
          onDismiss={close}
          className={styles.selMenu}
        >
          <div id={listId} role="listbox" data-ss-pop="" aria-label={title || "选项列表"}>
            {groups.map((g, gi) => (
              <Fragment key={g.label ?? `g${gi}`}>
                {g.label ? <MenuTitle>{g.label}</MenuTitle> : null}
                {g.options.map((opt) => (
                  <MenuItem
                    key={opt.value}
                    label={opt.label}
                    checked={opt.value === value}
                    onClick={() => {
                      close();
                      if (opt.value !== value) onChange?.(opt.value);
                    }}
                  />
                ))}
              </Fragment>
            ))}
          </div>
        </Popover>
      ) : null}
    </div>
  );
}
