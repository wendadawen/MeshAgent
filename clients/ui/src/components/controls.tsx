// 基础控件：按钮、图标按钮、开关、分段选择、下拉选择、输入框、标签、状态点、进度条。

import { useRef, type ButtonHTMLAttributes, type InputHTMLAttributes, type ReactNode } from "react";
import { useCopyFeedback } from "./asyncHooks";
import { Icon } from "./Icon";
import styles from "./controls.module.css";
import layoutStyles from "./layout.module.css";

export { ImageAttachments } from "./ImageAttachments";
export { Select } from "./Select";

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(" ");

export function Button(
  props: ButtonHTMLAttributes<HTMLButtonElement> & {
    /** link 为无底色蓝字，dangerLink 为无底色红字。 */
    variant?: "primary" | "ghost" | "danger" | "link" | "dangerLink";
    size?: "md" | "sm" | "xs";
  },
) {
  const { variant = "ghost", size = "md", className, type = "button", ...rest } = props;
  return (
    <button
      type={type}
      className={cx(styles.btn, styles[variant], styles[size], className)}
      {...rest}
    />
  );
}

export function IconButton(
  props: ButtonHTMLAttributes<HTMLButtonElement> & { size?: "md" | "sm" | "row"; active?: boolean },
) {
  const { size = "md", active, className, type = "button", ...rest } = props;
  return (
    <button
      type={type}
      className={cx(styles.ib, styles[`ib-${size}`], active && styles.ibOn, className)}
      {...rest}
    />
  );
}

/** 复制按钮：成功后图标变对勾，不弹提示；失败由 `onCopy` 说明。 */
export function CopyButton(props: {
  text: string | (() => string);
  title: string;
  onCopy: (text: string) => Promise<boolean>;
  iconSize?: number;
  className?: string;
}) {
  const { copied, copy } = useCopyFeedback(props.onCopy);
  return (
    <IconButton
      size="sm"
      title={copied ? "已复制" : props.title}
      className={cx(copied && styles.copied, props.className)}
      onClick={() => copy(typeof props.text === "string" ? props.text : props.text())}
    >
      <Icon name={copied ? "check" : "copy"} size={props.iconSize ?? 13} />
    </IconButton>
  );
}

export function Switch(props: {
  on: boolean;
  onChange?: (on: boolean) => void;
  label?: string;
  disabled?: boolean;
}) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={props.on}
      aria-label={props.label}
      disabled={props.disabled}
      className={cx(styles.sw, props.on && styles.swOn)}
      onClick={() => props.onChange?.(!props.on)}
    />
  );
}

export function Segmented<T extends string>(props: {
  value: T;
  options: readonly (readonly [T, ReactNode])[];
  onChange: (value: T) => void;
  disabled?: boolean;
}) {
  const btnRefs = useRef<Array<HTMLButtonElement | null>>([]);
  btnRefs.current.length = props.options.length;
  const checkedIdx = props.options.findIndex(([v]) => v === props.value);
  const tabbableIdx = checkedIdx >= 0 ? checkedIdx : 0;

  return (
    <div className={styles.seg} role="radiogroup">
      {props.options.map(([value, label], idx) => (
        <button
          key={value}
          ref={(el) => {
            btnRefs.current[idx] = el;
          }}
          type="button"
          role="radio"
          disabled={props.disabled}
          tabIndex={idx === tabbableIdx ? 0 : -1}
          aria-checked={value === props.value}
          className={cx(styles.segBtn, value === props.value && styles.segOn)}
          onClick={() => props.onChange(value)}
          onKeyDown={(e) => {
            if (props.disabled || props.options.length === 0) return;
            let nextIdx: number | null = null;
            if (e.key === "ArrowRight" || e.key === "ArrowDown") {
              nextIdx = (idx + 1) % props.options.length;
            } else if (e.key === "ArrowLeft" || e.key === "ArrowUp") {
              nextIdx = (idx - 1 + props.options.length) % props.options.length;
            } else if (e.key === "Home") {
              nextIdx = 0;
            } else if (e.key === "End") {
              nextIdx = props.options.length - 1;
            }
            if (nextIdx === null) return;
            e.preventDefault();
            const nextOpt = props.options[nextIdx];
            if (!nextOpt) return;
            btnRefs.current[nextIdx]?.focus({ preventScroll: true });
            if (nextOpt[0] !== props.value) props.onChange(nextOpt[0]);
          }}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

export function TextInput(props: InputHTMLAttributes<HTMLInputElement> & { grow?: boolean }) {
  const { grow, className, ...rest } = props;
  return (
    <input
      className={cx(styles.inp, grow && styles.grow, className)}
      autoComplete="off"
      {...rest}
    />
  );
}

export function Tag(props: { children: ReactNode; accent?: boolean }) {
  return <span className={cx(styles.tag, props.accent && styles.tagAccent)}>{props.children}</span>;
}

/** 通用无边框紧凑翻页器（供 Git Diff 与多文件审阅顶栏共用）：零外框、触屏自动扩大隐形点击区。 */
export function InlineStepper(props: {
  index: number;
  count: number;
  groupLabel: string;
  prevLabel: string;
  nextLabel: string;
  onStep: (delta: -1 | 1) => void;
  dataAttr?: string;
}) {
  const { index, count, groupLabel, prevLabel, nextLabel, onStep, dataAttr } = props;
  const atStart = index <= 0;
  const atEnd = index >= count - 1;
  return (
    <div
      className={layoutStyles.stepper}
      role="group"
      aria-label={groupLabel}
      {...(dataAttr ? { [dataAttr]: "" } : {})}
    >
      <button
        type="button"
        className={layoutStyles.stepperBtn}
        title={prevLabel}
        aria-label={prevLabel}
        disabled={atStart}
        onClick={() => onStep(-1)}
      >
        <Icon name="chevR" size={12} className={layoutStyles.stepperPrev} />
      </button>
      <span className={layoutStyles.stepperCount} aria-live="polite">
        {index + 1} / {count}
      </span>
      <button
        type="button"
        className={layoutStyles.stepperBtn}
        title={nextLabel}
        aria-label={nextLabel}
        disabled={atEnd}
        onClick={() => onStep(1)}
      >
        <Icon name="chevR" size={12} />
      </button>
    </div>
  );
}

export type DotTone =
  "idle" | "running" | "waiting" | "unread" | "error" | "online" | "relay" | "warn" | "offline";

/** 会话与连接状态指示器：运行中用蓝色旋转环、已完成未读用绿色对勾，与静态圆点彻底区隔。 */
export function StatusDot(props: { tone: DotTone; large?: boolean; title?: string }) {
  if (props.tone === "running") {
    return (
      <span
        data-tone="running"
        className={cx(styles.dotSlot, styles.dotRunning, props.large && styles.dotSlotLarge)}
        title={props.title}
      >
        <Icon name="spin" size={props.large ? 14 : 12} spin />
      </span>
    );
  }
  if (props.tone === "unread") {
    return (
      <span
        data-tone="unread"
        className={cx(styles.dotSlot, styles.dotUnread, props.large && styles.dotSlotLarge)}
        title={props.title}
      >
        <Icon name="check" size={props.large ? 14 : 12} />
      </span>
    );
  }
  return (
    <span
      data-tone={props.tone}
      className={cx(styles.dotSlot, props.large && styles.dotSlotLarge)}
      title={props.title}
    >
      <span
        className={cx(styles.dot, styles[`dot-${props.tone}`], props.large && styles.dotLarge)}
      />
    </span>
  );
}

/** 进度条用 SVG 绘制，宽度是元素属性而非内联样式；支持「已用」与「剩余电量」两种告警方向。 */
export function ProgressBar(props: {
  percent: number;
  variant: "thin" | "meter" | "line";
  warnAt: number;
  errAt?: number;
  tone?: "used" | "remaining";
}) {
  const pct = Number.isFinite(props.percent) ? Math.max(0, Math.min(100, props.percent)) : 0;
  const errAt = props.errAt ?? 5;
  const fillClass =
    props.tone === "remaining"
      ? pct <= errAt
        ? styles.barErr
        : pct <= props.warnAt
          ? styles.barWarn
          : styles.barFill
      : pct > props.warnAt
        ? styles.barWarn
        : styles.barFill;
  return (
    <svg
      className={cx(styles.bar, styles[props.variant])}
      preserveAspectRatio="none"
      viewBox="0 0 100 1"
      aria-hidden="true"
    >
      <rect className={styles.barTrack} width="100" height="1" />
      <rect className={fillClass} width={pct} height="1" />
    </svg>
  );
}
