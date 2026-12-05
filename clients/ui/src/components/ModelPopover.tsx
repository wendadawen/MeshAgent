// 模型/推理强度/快速档弹出选择器（严格对齐 docs/prototype/meshagent.html 的 .mpop）。

import type { ModelInfo, ProviderKind } from "../protocol";
import { Icon, VENDOR_LABELS } from "./Icon";
import styles from "./ModelPopover.module.css";

export const EFFORT_LABELS: Record<string, string> = {
  none: "关闭",
  minimal: "极低",
  low: "低",
  medium: "中",
  high: "高",
  xhigh: "极高",
  max: "最大",
  ultra: "极致",
};

export function formatLimit(limit: number | null): string {
  if (!limit) return "";
  if (limit >= 1_000_000) return `${Math.round(limit / 100_000) / 10}M`;
  return `${Math.round(limit / 1000)}k`;
}

export function formatModelBadge(label: string, effort: string | null, fast: boolean): string {
  const parts = [label];
  if (effort) parts.push(EFFORT_LABELS[effort] ?? effort);
  if (fast) parts.push("快速");
  return parts.join(" · ");
}

export function ModelPopover(props: {
  provider: ProviderKind;
  models: ModelInfo[];
  currentModel: string;
  currentEffort: string | null;
  currentFast: boolean;
  busy: boolean;
  onChange: (model: string, effort: string | null, fast: boolean) => void;
}) {
  const list: ModelInfo[] =
    props.models.length > 0
      ? props.models
      : [
          {
            id: props.currentModel,
            label: props.currentModel,
            context_limit: null,
            efforts: [],
            default_effort: null,
            supports_fast: false,
            supports_image: true,
          },
        ];
  const active = list.find((m) => m.id === props.currentModel) ?? null;
  const paramText = [props.currentModel, props.currentEffort, props.currentFast ? "fast" : null]
    .filter(Boolean)
    .join(" · ");

  return (
    <div className={styles.pop}>
      <div className={styles.head}>{VENDOR_LABELS[props.provider]}</div>
      <div className={styles.list}>
        {list.map((m) => (
          <button
            key={m.id}
            type="button"
            className={styles.row}
            onClick={() => props.onChange(m.id, m.default_effort, m.supports_fast && props.currentFast)}
          >
            <span className={styles.name}>{m.label}</span>
            <span className={styles.meta}>
              {m.supports_image === false ? "不收图片 · " : ""}
              {formatLimit(m.context_limit)}
            </span>
            <span className={styles.ck}>
              {m.id === props.currentModel ? <Icon name="check" size={14} /> : null}
            </span>
          </button>
        ))}
      </div>

      {active && active.efforts.length > 1 ? (
        <>
          <div className={styles.sep} />
          <div className={styles.mrowp}>
            <span>推理强度</span>
            <div className={styles.seg}>
              {active.efforts.map((eff) => (
                <button
                  key={eff}
                  type="button"
                  className={props.currentEffort === eff ? styles.segOn : styles.segBtn}
                  onClick={() => props.onChange(props.currentModel, eff, props.currentFast)}
                >
                  {EFFORT_LABELS[eff] ?? eff}
                </button>
              ))}
            </div>
          </div>
        </>
      ) : null}

      {active?.supports_fast ? (
        <div className={styles.mrowp}>
          <span>快速档</span>
          <button
            type="button"
            role="switch"
            aria-checked={props.currentFast}
            className={props.currentFast ? `${styles.sw} ${styles.swOn}` : styles.sw}
            onClick={() => props.onChange(props.currentModel, props.currentEffort, !props.currentFast)}
          />
        </div>
      ) : null}

      <div className={styles.foot}>
        <span className={styles.mono}>{paramText}</span>
        {props.busy ? <span>下一轮生效</span> : null}
      </div>
    </div>
  );
}
