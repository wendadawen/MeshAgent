// 回合内联性能摘要与逐次推理明细表：双端统一精简直出耗时、TPS、输入/输出与缓存命中率，多步明细按需展开。

import { memo, useCallback, type MouseEvent } from "react";
import { Icon } from "../../components/Icon";
import {
  formatCacheSummary,
  formatTokRate,
  fullTime,
  nextRelCompactDelayMs,
  relAgo,
  relCompact,
  tokens,
} from "../../lib/format";
import { calcFinishedTokRate } from "../../state/timing";
import { MAX_TURN_INFERENCES, calcTurnInferences, formatStreamMs } from "../../state/timing";
import type { TurnEntry } from "../../state/types";
import { useScheduledText } from "../hooks";
import styles from "./TurnTiming.module.css";

const safeNonNeg = (n: number): number => (Number.isFinite(n) && n > 0 ? n : 0);

/** 独立叶节点按相对时间真实跳变边界更新文案，杜绝时间戳变化波及回合页脚与整条会话流重绘。 */
export const RelativeAgo = memo(function RelativeAgo(props: { ts: number; active?: boolean }) {
  const { ts, active = true } = props;
  const compute = useCallback((now: number) => relCompact(ts, now), [ts]);
  const nextDelay = useCallback((now: number) => nextRelCompactDelayMs(ts, now), [ts]);
  return <>{useScheduledText(compute, nextDelay, active)}</>;
});

/** 同步刷新相对时间与 aria-label，避免无障碍文案冻结在挂载时刻。 */
export const TurnTimeLabel = memo(function TurnTimeLabel(props: {
  finishedAt: number;
  absTime: string;
  statusText?: string;
  durationText: string;
  active?: boolean;
  tone?: "default" | "error";
  className?: string;
  agoClassName?: string;
  durationClassName?: string;
}) {
  const { finishedAt, absTime, statusText, durationText, active = true, tone } = props;
  const computeText = useCallback((now: number) => relCompact(finishedAt, now), [finishedAt]);
  const computeAria = useCallback(
    (now: number) =>
      [relAgo(finishedAt, now), absTime, statusText, durationText].filter(Boolean).join(" · "),
    [finishedAt, absTime, statusText, durationText],
  );
  const nextDelay = useCallback(
    (now: number) => nextRelCompactDelayMs(finishedAt, now),
    [finishedAt],
  );
  const relText = useScheduledText(computeText, nextDelay, active);
  const ariaLabel = useScheduledText(computeAria, nextDelay, active);
  return (
    <span className={props.className} title={absTime} aria-label={ariaLabel} data-turn-time="">
      <span className={props.agoClassName}>
        <Icon name={tone === "error" ? "alert" : "clock"} size={tone === "error" ? 12 : 11} />
        {relText}
      </span>
      {statusText ? <span>{statusText}</span> : null}
      <span className={props.durationClassName}>{durationText}</span>
    </span>
  );
});

export const TurnMetricsInline = memo(function TurnMetricsInline(props: {
  turn: TurnEntry;
  finishedAt: number;
  active?: boolean;
  statusText?: string;
  durationText: string;
  leadingTitle?: string;
  tone?: "default" | "error";
  stepsOpen: boolean;
  onToggleSteps: (e: MouseEvent<HTMLButtonElement>) => void;
}) {
  const { turn } = props;
  const rate = calcFinishedTokRate(turn);
  const inferences = calcTurnInferences(turn);
  const usage = turn.usage;
  const inTok = usage ? safeNonNeg(usage.input_tokens) : 0;
  const outTok = usage ? safeNonNeg(usage.output_tokens) : 0;
  const cacheRead = usage ? safeNonNeg(usage.cache_read_tokens) : 0;
  const cacheCreate = usage ? safeNonNeg(usage.cache_creation_tokens) : 0;
  const rawCacheText = usage ? formatCacheSummary(cacheRead, cacheCreate, "short") : null;
  const cacheText =
    rawCacheText && inTok === 0 && cacheRead > 0 && !/[\u4e00-\u9fa5]/.test(rawCacheText)
      ? `缓存 ${rawCacheText}`
      : rawCacheText;
  // Anthropic 口径下 input_tokens 不含 cache_read_tokens，需并入总输入基数避免 900/(900+100)=90% 被误夹为 100%。
  const hitDenom = cacheRead > inTok ? inTok + cacheRead + cacheCreate : inTok;
  const rawHitPct = hitDenom > 0 && cacheRead > 0 ? (cacheRead / hitDenom) * 100 : null;
  const cacheHitLabel =
    rawHitPct === null
      ? null
      : rawHitPct < 0.5
        ? "<1%"
        : `${Math.min(100, Math.round(rawHitPct))}%`;
  const validDur = Number.isFinite(turn.durationMs) && turn.durationMs > 0;
  const rateText =
    validDur && rate && Number.isFinite(rate.rate) && rate.rate > 0
      ? formatTokRate(rate.rate, rate.estimated)
      : null;
  const absTime = props.leadingTitle ?? fullTime(props.finishedAt);

  return (
    <div
      className={props.tone === "error" ? `${styles.strip} ${styles.stripErr}` : styles.strip}
      role="group"
      aria-label="本轮性能摘要"
    >
      <TurnTimeLabel
        finishedAt={props.finishedAt}
        absTime={absTime}
        statusText={props.statusText}
        durationText={props.durationText}
        active={props.active}
        tone={props.tone}
        className={props.tone === "error" ? `${styles.time} ${styles.timeErr}` : styles.time}
        agoClassName={styles.ago}
        durationClassName={props.tone === "error" ? undefined : styles.duration}
      />

      {rateText ? (
        <span className={`${styles.val} ${styles.accent}`} title={`生成速率 ${rateText}`}>
          {rateText}
        </span>
      ) : null}

      {usage ? (
        <>
          <span className={styles.tokenPair}>
            <span className={`${styles.val} ${styles.tokIn}`} title={`输入 ${tokens(inTok)}`}>
              <span className={styles.arrow} aria-hidden="true">
                ↑
              </span>
              {tokens(inTok)}
            </span>
            <span className={`${styles.val} ${styles.tokOut}`} title={`输出 ${tokens(outTok)}`}>
              <span className={styles.arrow} aria-hidden="true">
                ↓
              </span>
              {tokens(outTok)}
            </span>
          </span>
          {cacheText ? (
            <span className={styles.item} title={`缓存：${cacheText}`}>
              {cacheHitLabel !== null ? (
                <span className={styles.hitBadge}>{cacheHitLabel}</span>
              ) : (
                <span className={styles.val}>{cacheText}</span>
              )}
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
          <span>{inferences.steps.length} 步</span>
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
    <div className={styles.stepsCard} role="region" aria-label="逐次推理">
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
              const sIn = safeNonNeg(step.inputTokens);
              const sOut = safeNonNeg(step.outputTokens);
              const sCacheRead = safeNonNeg(step.cacheReadTokens);
              const sCacheCreate = safeNonNeg(step.cacheCreationTokens);
              const cacheMeta = formatCacheSummary(sCacheRead, sCacheCreate, "step");
              const validStreamMs =
                step.streamMs !== null && Number.isFinite(step.streamMs) && step.streamMs >= 0
                  ? step.streamMs
                  : null;
              const validTps =
                step.tps !== null && Number.isFinite(step.tps) && step.tps > 0 ? step.tps : null;
              return (
                <tr key={step.index}>
                  <td className={styles.stepIdx}>{step.index}</td>
                  <td className={styles.stepModel} title={step.model ?? undefined}>
                    {step.model ?? "—"}
                  </td>
                  <td className={styles.num} title={cacheMeta ?? undefined}>
                    <span>{tokens(sIn)}</span>
                    {cacheMeta ? <span className={styles.cellSub}>{cacheMeta}</span> : null}
                  </td>
                  <td className={styles.num}>{tokens(sOut)}</td>
                  <td className={styles.num}>
                    {validStreamMs !== null ? formatStreamMs(validStreamMs) : "—"}
                  </td>
                  <td className={styles.num}>
                    {validTps !== null ? formatTokRate(validTps, false) : "—"}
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
