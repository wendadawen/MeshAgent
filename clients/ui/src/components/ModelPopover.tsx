// 纯展示模型/推理强度/快速档弹出选择器（供 ComposerBar 复用）。

import type { ModelInfo, ProviderKind } from "../protocol";
import { Icon, VENDOR_LABELS } from "./Icon";
import styles from "./ModelPopover.module.css";

export const EFFORT_LABELS: Record<string, string> = {
  low: "低",
  medium: "中",
  high: "高",
  xhigh: "极高",
  max: "最大",
};

export function ModelPopover(props: {
  provider: ProviderKind;
  models: ModelInfo[];
  currentModel: string;
  currentEffort: string | null;
  currentFast: boolean;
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

  return (
    <div className={styles.pop}>
      <div className={styles.head}>{VENDOR_LABELS[props.provider]} · 模型与推理</div>
      <div className={styles.list}>
        {list.map((m) => (
          <button
            key={m.id}
            type="button"
            className={m.id === props.currentModel ? `${styles.row} ${styles.rowOn}` : styles.row}
            onClick={() => props.onChange(m.id, m.default_effort, m.supports_fast && props.currentFast)}
          >
            <span className={styles.name}>{m.label}</span>
            {m.id === props.currentModel ? <Icon name="check" size={13} className={styles.accent} /> : null}
          </button>
        ))}
      </div>
      {active && active.efforts.length > 0 ? (
        <div className={styles.section}>
          <span className={styles.label}>推理强度</span>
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
      ) : null}
      {active?.supports_fast ? (
        <div className={styles.section}>
          <span className={styles.label}>快速档</span>
          <button
            type="button"
            className={props.currentFast ? `${styles.fast} ${styles.fastOn}` : styles.fast}
            onClick={() => props.onChange(props.currentModel, props.currentEffort, !props.currentFast)}
          >
            <Icon name="bolt" size={12} />
            <span>{props.currentFast ? "已开启" : "关闭"}</span>
          </button>
        </div>
      ) : null}
    </div>
  );
}
