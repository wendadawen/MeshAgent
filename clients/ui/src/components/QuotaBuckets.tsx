// 官方额度桶的纯展示。调用方传入已格式化文案，并各自指定剩余百分比告警阈值。

import { ProgressBar } from "./controls";
import styles from "./QuotaBuckets.module.css";

export interface QuotaBucketItem {
  key: string;
  label: string;
  remainingPercent: number | null;
  resetText: string | null;
  detail?: string | null;
  /** 消耗速率明显快于窗口时间推进时淡显「偏快」。 */
  paceWarn?: boolean;
}

function pctClass(rem: number, zeroAt: number, lowAt: number): string | undefined {
  if (rem <= zeroAt) return styles.pctZero;
  if (rem <= lowAt) return styles.pctLow;
  return styles.pct;
}

export function QuotaBuckets(props: {
  items: QuotaBucketItem[];
  /** 剩余百分比小于等于该值时使用错误色。额度页为 0，会话弹层为 5。 */
  zeroAt: number;
  /** 剩余百分比小于等于该值时使用警告色，并传给进度条。 */
  lowAt: number;
  variant: "page" | "compact";
}) {
  if (props.variant === "page") {
    return (
      <div className={styles.page}>
        {props.items.map((item) => {
          const rem = item.remainingPercent;
          return (
            <div key={item.key} className={styles.pageItem}>
              <div className={styles.pageRow}>
                <span className={styles.pageLabel}>{item.label}</span>
                <span className={styles.pageMeta}>
                  {rem !== null ? (
                    <span className={pctClass(rem, props.zeroAt, props.lowAt)}>剩余 {rem}%</span>
                  ) : (
                    <span className={styles.na}>暂不适用</span>
                  )}
                  {item.paceWarn && rem !== null && rem > 0 ? (
                    <span className={styles.paceWarn}>偏快</span>
                  ) : null}
                  {item.resetText ? <span className={styles.na}>{item.resetText}</span> : null}
                </span>
              </div>
              {rem !== null ? (
                <ProgressBar percent={rem} variant="meter" tone="remaining" warnAt={props.lowAt} />
              ) : null}
              {item.detail ? <div className={styles.detail}>{item.detail}</div> : null}
            </div>
          );
        })}
      </div>
    );
  }

  return (
    <div className={styles.compact}>
      {props.items.map((item) => {
        const rem = item.remainingPercent ?? 0;
        return (
          <div key={item.key} className={styles.compactItem}>
            <div className={styles.compactRow}>
              <span className={styles.compactLabel} title={item.label}>
                {item.label}
              </span>
              <span className={styles.compactMeta}>
                {item.paceWarn && rem > 0 ? <span className={styles.paceWarn}>偏快</span> : null}
                <span className={pctClass(rem, props.zeroAt, props.lowAt)}>剩余 {rem}%</span>
              </span>
            </div>
            <ProgressBar percent={rem} variant="meter" tone="remaining" warnAt={props.lowAt} />
            {item.resetText ? <div className={styles.reset}>{item.resetText}</div> : null}
          </div>
        );
      })}
    </div>
  );
}
