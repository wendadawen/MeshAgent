// 回合内联性能摘要与逐次推理明细表：核心耗时、模型、TTFT/TPS、输入/输出与缓存命中率直接可见，免点击展开。

import { memo, type MouseEvent, type ReactNode } from "react";
import { Icon } from "../../components/Icon";
import { compactDuration, formatCacheSummary, formatTokRate, tokens } from "../../state/format";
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

export const TurnMetricsInline = memo(function TurnMetricsInline(props: {
  turn: TurnEntry;
  modelLabel?: string | null;
  relativeTime: ReactNode;
  statusText?: string;
  durationText: string;
  leadingTitle?: string;
  tone?: "default" | "error";
  stepsOpen: boolean;
  onToggleSteps: (e: MouseEvent<HTMLButtonElement>) => void;
}) {
  const { turn } = props;
  const { ttft } = calcTurnTiming(turn);
  const rate = calcFinishedTokRate(turn);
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
  const rateText = rate ? formatTokRate(rate.rate, rate.estimated) : null;

  return (
    <div
      className={props.tone === "error" ? `${styles.strip} ${styles.stripErr}` : styles.strip}
      role="group"
      aria-label="本轮性能摘要"
    >
      <span
        className={props.tone === "error" ? `${styles.time} ${styles.timeErr}` : styles.time}
        title={props.leadingTitle}
        data-turn-time=""
      >
        {props.tone === "error" ? <Icon name="alert" size={12} /> : null}
        <span className={styles.desktopOnly}>
          {props.relativeTime}
          {" · "}
        </span>
        {props.statusText ? `${props.statusText} · ` : null}
        {props.durationText}
      </span>

      {modelDisplay ? (
        <span className={`${styles.model} ${styles.desktopOnly}`} title={turn.model ?? undefined}>
          {modelDisplay}
        </span>
      ) : null}

      {turn.waitMs > 1000 ? (
        <span className={`${styles.item} ${styles.desktopOnly}`}>
          <span className={styles.label}>等待</span>
          <span className={styles.val}>{compactDuration(turn.waitMs)}</span>
        </span>
      ) : null}

      {ttft.value !== null ? (
        <span className={`${styles.item} ${styles.desktopOnly}`}>
          <span className={styles.label}>TTFT</span>
          <span className={styles.val}>{formatTtft(ttft)}</span>
        </span>
      ) : null}

      {rateText ? (
        <span className={`${styles.val} ${styles.accent}`} title={`生成速率 ${rateText}`}>
          {rateText}
        </span>
      ) : null}

      {usage ? (
        <>
          <span className={styles.tokenPair}>
            <span className={styles.val} title={`输入 ${tokens(usage.input_tokens)}`}>
              <span className={styles.arrow} aria-hidden="true">
                ↑
              </span>
              {tokens(usage.input_tokens)}
            </span>
            <span className={styles.val} title={`输出 ${tokens(usage.output_tokens)}`}>
              <span className={styles.arrow} aria-hidden="true">
                ↓
              </span>
              {tokens(usage.output_tokens)}
            </span>
          </span>
          {cacheText ? (
            <span className={styles.item} title={`缓存：${cacheText}`}>
              {cacheHitPct !== null ? (
                <span className={styles.hitBadge}>{cacheHitPct}%</span>
              ) : null}
              {cacheHitPct === null ? (
                <span className={styles.val}>{cacheText}</span>
              ) : usage.cache_creation_tokens > 0 ? (
                <span className={`${styles.val} ${styles.desktopOnly}`}>
                  写 {tokens(usage.cache_creation_tokens)}
                </span>
              ) : null}
            </span>
          ) : null}
        </>
      ) : null}

      {inferences.steps.length > 0 ? (
        <button
          type="button"
          className={
            props.stepsOpen ? `${styles.stepsBtn} ${styles.stepsBtnOpen}` : styles.stepsBtn
          }
          aria-expanded={props.stepsOpen}
          aria-label={`逐次推理明细：${inferences.steps.length} 步`}
          onClick={props.onToggleSteps}
        >
          <span>
            {inferences.steps.length} 步<span className={styles.desktopOnly}>推理</span>
          </span>
          <Icon name={props.stepsOpen ? "chevD" : "chevR"} size={11} className={styles.chev} />
        </button>
      ) : null}
    </div>
  );
});

export const TurnInferenceTable = memo(function TurnInferenceTable(props: {
  inferences: ReturnType<typeof calcTurnInferences>;
}) {
  const { inferences } = props;
  if (inferences.steps.length === 0) return null;

  return (
    <div className={styles.stepsCard} role="region" aria-label="逐次推理明细">
      <div className={styles.stepsHead}>
        <span>逐次推理 · {inferences.steps.length}</span>
        {inferences.capped ? <span className={styles.cap}>前 {MAX_TURN_INFERENCES} 步</span> : null}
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
  );
});
