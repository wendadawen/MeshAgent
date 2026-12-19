// 基础控件：按钮、图标按钮、开关、分段选择、下拉选择、输入框、标签、状态点、进度条。

import {
  Fragment,
  memo,
  type ButtonHTMLAttributes,
  type InputHTMLAttributes,
  type ReactNode,
} from "react";
import type { ImageAttachment } from "../protocol";
import { Icon } from "./Icon";
import styles from "./controls.module.css";

const cx = (...names: (string | false | undefined)[]) => names.filter(Boolean).join(" ");

export function Button(
  props: ButtonHTMLAttributes<HTMLButtonElement> & {
    variant?: "primary" | "ghost" | "danger";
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
  return (
    <div className={styles.seg} role="radiogroup">
      {props.options.map(([value, label]) => (
        <button
          key={value}
          type="button"
          role="radio"
          disabled={props.disabled}
          aria-checked={value === props.value}
          className={cx(styles.segBtn, value === props.value && styles.segOn)}
          onClick={() => props.onChange(value)}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

export function Select(props: {
  value: string;
  onChange?: (value: string) => void;
  groups: { label?: string; options: { value: string; label: string }[] }[];
  title?: string;
  wide?: boolean;
  disabled?: boolean;
}) {
  const renderOptions = (opts: { value: string; label: string }[]) =>
    opts.map((o) => (
      <option key={o.value} value={o.value}>
        {o.label}
      </option>
    ));
  return (
    <select
      className={cx(styles.sel, props.wide && styles.selWide)}
      value={props.value}
      title={props.title}
      disabled={props.disabled}
      onChange={(e) => props.onChange?.(e.target.value)}
    >
      {props.groups.map((g, i) =>
        g.label ? (
          <optgroup key={g.label} label={g.label}>
            {renderOptions(g.options)}
          </optgroup>
        ) : (
          <Fragment key={`g${i}`}>{renderOptions(g.options)}</Fragment>
        ),
      )}
    </select>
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
  variant: "thin" | "meter";
  warnAt: number;
  tone?: "used" | "remaining";
}) {
  const pct = Math.max(0, Math.min(100, props.percent));
  const fillClass =
    props.tone === "remaining"
      ? pct <= 5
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

/** 图片附件缩略条（供消息气泡预览与输入舱待发区共用）。 */
export const ImageAttachments = memo(function ImageAttachments(props: {
  images: ImageAttachment[];
  align?: "end" | "composer";
  onOpen?: (src: string) => void;
  onRemove?: (index: number) => void;
}) {
  if (props.images.length === 0) return null;
  const cls = props.align === "composer" ? `${styles.atts} ${styles.attsComposer}` : styles.atts;
  return (
    <div className={cls}>
      {props.images.map((img, i) => {
        const hasData = img.data_base64.trim().length > 0;
        const src = hasData ? `data:${img.mime_type};base64,${img.data_base64}` : "";
        if (props.onOpen && hasData) {
          return (
            <button
              key={`${img.name}${i}`}
              type="button"
              className={`${styles.att} ${styles.attZoom}`}
              title={img.name}
              onClick={() => props.onOpen?.(src)}
            >
              <img className={styles.attThumb} src={src} loading="lazy" decoding="async" alt="" />
              <span className={styles.attName}>{img.name}</span>
            </button>
          );
        }
        return (
          <div key={`${img.name}${i}`} className={styles.att} title={img.name}>
            {hasData ? (
              <img className={styles.attThumb} src={src} loading="lazy" decoding="async" alt="" />
            ) : (
              <span className={styles.attPlaceholder} aria-hidden="true">
                <Icon name="image" size={14} />
              </span>
            )}
            <span className={styles.attName}>{img.name}</span>
            {props.onRemove ? (
              <button
                type="button"
                className={styles.attRemove}
                aria-label="移除"
                onClick={() => props.onRemove?.(i)}
              >
                <Icon name="x" size={10} />
              </button>
            ) : null}
          </div>
        );
      })}
    </div>
  );
});
