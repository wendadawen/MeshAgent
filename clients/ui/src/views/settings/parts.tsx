// 设置页通用排版与设置项标签单一真源：分组标题、卡片、行、空状态行与选项字典。

import { useState, type ReactNode } from "react";
import { useSubmitLock } from "../../components/asyncHooks";
import { Select, TextInput } from "../../components/controls";
import { Icon } from "../../components/Icon";
import { useCompositionGuard } from "../../components/keys";
import { reportError } from "../../state/errors";
import type { NotifyPrefs, ThemePref } from "../../state/prefs";
import type { MeshState } from "../../state/store";
import styles from "./Settings.module.css";

export const THEME_OPTIONS = [
  ["system", "跟随系统"],
  ["light", "亮色"],
  ["dark", "暗色"],
] as const satisfies readonly (readonly [ThemePref, string])[];

export const THEME_LABELS: Record<ThemePref, string> = Object.fromEntries(THEME_OPTIONS) as Record<
  ThemePref,
  string
>;

export const NETWORK_MODE_OPTIONS = [
  ["auto", "自动"],
  ["lan_only", "仅局域网"],
  ["relay_only", "仅中继"],
] as const;

type NetworkModeKey = (typeof NETWORK_MODE_OPTIONS)[number][0];

export const NETWORK_MODE_LABELS: Record<NetworkModeKey, string> = Object.fromEntries(
  NETWORK_MODE_OPTIONS,
) as Record<NetworkModeKey, string>;

export const NOTIFY_ROWS: readonly { key: keyof NotifyPrefs; label: string }[] = [
  { key: "approval", label: "审批请求" },
  { key: "done", label: "任务完成" },
  { key: "failed", label: "异常与卡死" },
  { key: "sound", label: "提示音" },
];

export function formatAppVersion(
  updateCurrent: string | null | undefined,
  connection: MeshState["connection"],
): string | undefined {
  if (updateCurrent) return `v${updateCurrent}`;
  if (connection.state === "connected") return `v${connection.server.version}`;
  return undefined;
}

export function Group(props: { title: string; hint?: string; extra?: ReactNode }) {
  const [hintOpen, setHintOpen] = useState(false);
  return (
    <div className={styles.group}>
      <div className={styles.groupBar}>
        <span>{props.title}</span>
        {props.hint ? (
          <button
            type="button"
            className={hintOpen ? `${styles.hint} ${styles.hintOn}` : styles.hint}
            aria-label="查看说明"
            aria-expanded={hintOpen}
            onClick={() => setHintOpen((v) => !v)}
          >
            <Icon name="info" size={13} />
          </button>
        ) : null}
        {props.extra ? (
          <>
            <span className={styles.spacer} />
            {props.extra}
          </>
        ) : null}
      </div>
      {props.hint && hintOpen ? <p className={styles.hintNote}>{props.hint}</p> : null}
    </div>
  );
}

export function Card(props: { children: ReactNode }) {
  return <div className={styles.card}>{props.children}</div>;
}

export function Row(props: {
  label: ReactNode;
  sub?: ReactNode;
  hint?: string;
  mono?: boolean;
  stacked?: boolean;
  icon?: ReactNode;
  onClick?: () => void;
  disabled?: boolean;
  /** 整行点击的结果：默认进入下一级或打开，`copy` 为复制。 */
  trail?: "chevR" | "copy";
  /** 传入即为折叠行，值为当前是否展开。 */
  expanded?: boolean;
  children?: ReactNode;
}) {
  const [hintOpen, setHintOpen] = useState(false);
  const body = (
    <>
      {props.icon}
      <div className={styles.rowText}>
        <b>
          {props.label}
          {props.hint && !props.onClick ? (
            <button
              type="button"
              className={hintOpen ? `${styles.hint} ${styles.hintOn}` : styles.hint}
              aria-label="查看说明"
              aria-expanded={hintOpen}
              onClick={() => setHintOpen((v) => !v)}
            >
              <Icon name="info" size={13} />
            </button>
          ) : null}
        </b>
        {props.sub ? (
          <small className={props.mono ? styles.mono : undefined}>{props.sub}</small>
        ) : null}
        {props.hint && hintOpen ? <p className={styles.hintNote}>{props.hint}</p> : null}
      </div>
      {props.children}
      {props.onClick ? (
        <Icon
          name={props.expanded ? "chevD" : (props.trail ?? "chevR")}
          size={14}
          className={styles.rowIco}
        />
      ) : null}
    </>
  );
  const rowCls = props.stacked ? `${styles.row} ${styles.rowStacked}` : styles.row;
  return props.onClick ? (
    <button
      type="button"
      className={`${rowCls} ${styles.click}`}
      disabled={props.disabled}
      aria-expanded={props.expanded}
      onClick={props.onClick}
    >
      {body}
    </button>
  ) : (
    <div className={rowCls}>{body}</div>
  );
}

export function Value(props: { children: ReactNode; tone?: "ok" | "off" }) {
  const tone = props.tone === "ok" ? styles.ok : props.tone === "off" ? styles.off : "";
  return <span className={`${styles.value} ${tone}`}>{props.children}</span>;
}

/** 列表末尾的「添加」。 */
export function AddRow(props: { disabled?: boolean; onClick: () => void }) {
  return (
    <button
      type="button"
      className={`${styles.row} ${styles.click} ${styles.add}`}
      disabled={props.disabled}
      onClick={props.onClick}
    >
      <Icon name="plus" size={14} />
      添加
    </button>
  );
}

const CUSTOM = "\0custom";

/** 下拉选择加「自定义…」：选中后原位变成输入框，回车或失焦保存，Esc 或留空放弃。 */
export function CustomSelect(props: {
  title: string;
  value: string;
  options: readonly { value: string; label: string }[];
  /** 不在选项里的自定义值如何显示。 */
  format?: (value: string) => string;
  placeholder: string;
  disabled?: boolean;
  onChange: (value: string) => Promise<boolean>;
}) {
  const { value, options } = props;
  const [draft, setDraft] = useState<string | null>(null);
  const lock = useSubmitLock(reportError);
  const ime = useCompositionGuard();
  const known = options.some((o) => o.value === value);
  const disabled = props.disabled || lock.busy;
  const save = (next: string) =>
    lock.run(async () => {
      if (next === value || (await props.onChange(next))) setDraft(null);
    });
  if (draft === null) {
    return (
      <Select
        title={props.title}
        value={value}
        disabled={disabled}
        groups={[
          {
            options: [
              ...options,
              ...(known ? [] : [{ value, label: props.format?.(value) ?? value }]),
              { value: CUSTOM, label: "自定义…" },
            ],
          },
        ]}
        onChange={(next) => (next === CUSTOM ? setDraft(known ? "" : value) : save(next))}
      />
    );
  }
  const finish = () => (draft.trim() ? save(draft.trim()) : setDraft(null));
  return (
    <TextInput
      autoFocus
      aria-label={props.title}
      className={styles.inlineInput}
      value={draft}
      disabled={disabled}
      placeholder={props.placeholder}
      onChange={(e) => setDraft(e.target.value)}
      onBlur={finish}
      onCompositionStart={ime.onCompositionStart}
      onCompositionEnd={ime.onCompositionEnd}
      onKeyDown={(e) => {
        if (ime.shouldIgnoreKeyDown(e)) return;
        if (e.key === "Enter") finish();
        else if (e.key === "Escape") {
          e.stopPropagation();
          setDraft(null);
        }
      }}
    />
  );
}

/** 弹窗表单里的一项：字段名在上，出错原因在下。 */
export function Field(props: { label?: string; error?: string | null; children: ReactNode }) {
  return (
    <label className={styles.field}>
      {props.label ? <span>{props.label}</span> : null}
      {props.children}
      {props.error ? (
        <span className={styles.fieldErr} role="alert">
          {props.error}
        </span>
      ) : null}
    </label>
  );
}

export function EmptyRow(props: { children: ReactNode }) {
  return <div className={styles.empty}>{props.children}</div>;
}

export function ModelCheckRow(props: {
  label: string;
  checked: boolean;
  disabled?: boolean;
  extra?: ReactNode;
  trailing?: ReactNode;
  onToggle: () => void;
}) {
  const button = (
    <button
      type="button"
      role="checkbox"
      aria-checked={props.checked}
      disabled={props.disabled}
      className={props.checked ? styles.checkRow : `${styles.checkRow} ${styles.checkRowOff}`}
      onClick={props.onToggle}
    >
      <span className={props.checked ? `${styles.checkBox} ${styles.checkBoxOn}` : styles.checkBox}>
        {props.checked ? <Icon name="check" size={12} /> : null}
      </span>
      <span className={styles.checkName}>{props.label}</span>
      {props.extra}
    </button>
  );
  if (!props.trailing) return button;
  return (
    <div className={styles.checkRowWrap}>
      {button}
      {props.trailing}
    </div>
  );
}
