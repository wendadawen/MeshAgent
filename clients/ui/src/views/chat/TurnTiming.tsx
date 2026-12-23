// 单轮性能触发器与精简遥测卡片：突出 TTFT / TPS 与输入、输出、缓存命中率，按需展示逐次推理明细。

import { memo, type MouseEvent, type ReactNode } from "react";
import { Icon } from "../../components/Icon";
import {
  clock,
  compactDuration,
  formatCacheSummary,
  formatTokRate,
  fullTime,
  tokens,
} from "../../state/format";
import { calcFinishedTokRate } from "../../state/timelineHelpers";
import {
  MAX_TURN_INFERENCES,
  calcTurnInferences,
  calcTurnTiming,
  formatStreamMs,
  formatTtft,
} from "../../state/timing";
import type { TurnEntry } from "../../state/types";
import styles from "./TurnTiming.module.css";

export const TurnTimingTrigger = memo(function TurnTimingTrigger(props: {
  summary: ReactNode;
  ariaLabel?: string;
  open: boolean;
  tone?: "default" | "error";
  title?: string;
  onToggle: (e: MouseEvent<HTMLButtonElement>) => void;
}) {
  const cls = [
    styles.trigger,
    props.open ? styles.triggerOpen : "",
    props.tone === "error" ? styles.triggerErr : "",
  ]
    .filter(Boolean)
    .join(" ");
  const ariaLabel =
    props.ariaLabel ??
    (typeof props.summary === "string" ? `性能详情：${props.summary}` : "性能详情");

  return (
    <button
      type="button"
      className={cls}
      title={props.title}
      aria-expanded={props.open}
      aria-label={ariaLabel}
      onClick={props.onToggle}
    >
      {props.tone === "error" ? <Icon name="alert" size={12} /> : null}
      <span className={styles.triggerText}>{props.summary}</span>
      <Icon name={props.open ? "chevD" : "chevR"} size={11} className={styles.triggerChev} />
    </button>
  );
});

export const TurnTiming = memo(function TurnTiming(props: {
  turn: TurnEntry;
  modelLabel?: string | null;
}) {
  const { turn } = props;
  const { ttft } = calcTurnTiming(turn);
  const ttftText = ttft.value !== null ? formatTtft(ttft) : "—";
  const rate = calcFinishedTokRate(turn);
  const tpsText = rate ? formatTokRate(rate.rate, rate.estimated) : "—";
  const inferences = calcTurnInferences(turn);
  const usage = turn.usage;
  const cacheText = usage
    ? formatCacheSummary(usage.cache_read_tokens, usage.cache_creation_tokens, "short")
    : null;
  const cacheHitPct =
    usage && usage.input_tokens > 0 && usage.cache_read_tokens > 0
      ? Math.min(100, Math.round((usage.cache_read_tokens / usage.input_tokens) * 100))
      : null;
  const modelDisplay = props.modelLabel || turn.model;
  const hasHeader = Boolean(modelDisplay || turn.finishedAt !== null || turn.waitMs > 1000);

  return (
    <div className={styles.detail} role="region" aria-label="本轮性能详情">
      {hasHeader ? (
        <div className={styles.head}>
          <div className={styles.headLeft}>
            {modelDisplay ? (
              <span className={styles.modelName} title={turn.model ?? undefined}>
                {modelDisplay}
              </span>
            ) : null}
            {turn.waitMs > 1000 ? (
              <span className={styles.waitChip}>等待 {compactDuration(turn.waitMs)}</span>
            ) : null}
          </div>
          {turn.finishedAt !== null ? (
            <span className={styles.clock} title={fullTime(turn.finishedAt)}>
              {clock(turn.finishedAt)}
            </span>
          ) : null}
        </div>
      ) : null}

      <dl className={styles.speedGrid}>
        <div className={styles.kpiCell}>
          <dt className={styles.kpiLabel}>TTFT</dt>
          <dd className={styles.kpiValue}>{ttftText}</dd>
        </div>
        <div className={styles.kpiCell}>
          <dt className={styles.kpiLabel}>TPS</dt>
          <dd className={rate ? `${styles.kpiValue} ${styles.kpiAccent}` : styles.kpiValue}>
            {tpsText}
          </dd>
        </div>
      </dl>

      {usage ? (
        <div className={styles.tokenBand}>
          <dl className={cacheText ? styles.tokenGrid3 : styles.tokenGrid2}>
            <div className={styles.tokenCell}>
              <dt className={styles.tokenLabel}>输入</dt>
              <dd className={styles.tokenValue}>{tokens(usage.input_tokens)}</dd>
            </div>
            <div className={styles.tokenCell}>
              <dt className={styles.tokenLabel}>输出</dt>
              <dd className={styles.tokenValue}>{tokens(usage.output_tokens)}</dd>
            </div>
            {cacheText ? (
              <div className={styles.tokenCell}>
                <dt className={styles.tokenLabel}>
                  <span>缓存</span>
                  {cacheHitPct !== null ? (
                    <span className={styles.hitBadge}>{cacheHitPct}%</span>
                  ) : null}
                </dt>
                <dd className={styles.tokenValue}>{cacheText}</dd>
              </div>
            ) : null}
          </dl>
          {cacheHitPct !== null ? (
            <div className={styles.hitBarWrap} aria-hidden="true">
              <svg className={styles.hitBar} viewBox="0 0 100 3" preserveAspectRatio="none">
                <rect className={styles.hitTrack} x="0" y="0" width="100" height="3" rx="1.5" />
                <rect
                  className={styles.hitFill}
                  x="0"
                  y="0"
                  width={Math.max(2, cacheHitPct)}
                  height="3"
                  rx="1.5"
                />
              </svg>
            </div>
          ) : null}
        </div>
      ) : null}

      {inferences.steps.length > 0 ? (
        <div className={styles.stepsSection}>
          <div className={styles.stepsHead}>
            <span>逐次推理 · {inferences.steps.length}</span>
            {inferences.capped ? (
              <span className={styles.cap}>前 {MAX_TURN_INFERENCES} 步</span>
            ) : null}
          </div>
          <div className={styles.tableWrap}>
            <table className={styles.table} aria-label="逐次推理明细">
              <thead>
                <tr>
                  <th scope="col">#</th>
                  <th scope="col">模型</th>
                  <th scope="col" className={styles.num}>
                    输入
                  </th>
                  <th scope="col" className={styles.num}>
                    输出
                  </th>
                  <th scope="col" className={styles.num}>
                    流式耗时
                  </th>
                  <th scope="col" className={styles.num}>
                    TPS
                  </th>
                </tr>
              </thead>
              <tbody>
                {inferences.steps.map((step) => {
                  const cacheMeta = formatCacheSummary(
                    step.cacheReadTokens,
                    step.cacheCreationTokens,
                    "step",
                  );
                  return (
                    <tr key={step.index}>
                      <td className={styles.stepIdx}>{step.index}</td>
                      <td className={styles.stepModel} title={step.model ?? undefined}>
                        {step.model ?? "—"}
                      </td>
                      <td className={styles.num} title={cacheMeta ?? undefined}>
                        <span>{tokens(step.inputTokens)}</span>
                        {cacheMeta ? <span className={styles.cellSub}>{cacheMeta}</span> : null}
                      </td>
                      <td className={styles.num}>{tokens(step.outputTokens)}</td>
                      <td className={styles.num}>
                        {step.streamMs !== null ? formatStreamMs(step.streamMs) : "—"}
                      </td>
                      <td className={styles.num}>
                        {step.tps !== null ? formatTokRate(step.tps, false) : "—"}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        </div>
      ) : null}
    </div>
  );
});
