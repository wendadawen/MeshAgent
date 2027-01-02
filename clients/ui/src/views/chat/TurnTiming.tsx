// 回合内联性能摘要与逐次推理明细表：双端统一精简直出耗时、速度、首字时间、输入/输出与缓存命中率，窄屏按优先级隐藏，多步明细按需展开。

import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  type MouseEvent,
  type RefObject,
} from "react";
import { observeElementResize } from "../../components/asyncHooks";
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
import {
  MAX_TURN_INFERENCES,
  calcFinishedTokRate,
  calcTurnInferences,
  calcTurnTiming,
  formatStreamMs,
  formatTtft,
} from "../../state/timing";
import type { TurnEntry } from "../../state/types";
import { useScheduledText } from "../hooks";
import styles from "./TurnTiming.module.css";

const safeNonNeg = (n: number): number => (Number.isFinite(n) && n > 0 ? n : 0);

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
        {tone === "error" ? <Icon name="alert" size={12} /> : null}
        {relText}
      </span>
      {statusText ? <span>{statusText}</span> : null}
      <span>{durationText}</span>
    </span>
  );
});

/** 放不下时的隐藏顺序：自低优先级到高优先级，速度最后才隐藏；时间与步数按钮从不隐藏。 */
const FIT_HIDE_ORDER = ["cache", "input", "output", "ttft", "speed"] as const;

/** 先全部显示，再按优先级逐项隐藏直到不溢出。隐藏项 rect 为 0，不影响判断。 */
function fitMetrics(strip: HTMLElement | null): void {
  if (!strip) return;
  const items = FIT_HIDE_ORDER.map((key) =>
    strip.querySelector<HTMLElement>(`[data-fit="${key}"]`),
  );
  for (const item of items) {
    if (item) item.hidden = false;
  }
  // 子项按文档顺序排列且不换行，任一子项右边界越过条带即溢出；留 1px 余量防亚像素裁切。
  const overflowing = () => {
    const limit = strip.getBoundingClientRect().right - 1;
    return Array.from(strip.children).some((el) => el.getBoundingClientRect().right > limit);
  };
  for (const item of items) {
    if (!overflowing()) return;
    if (item) item.hidden = true;
  }
}

/** 每次渲染后校正内容；父容器宽度变化时重算（只观察父容器，避免随隐藏项收缩形成回环）。 */
function useFitMetrics(stripRef: RefObject<HTMLDivElement | null>): void {
  useLayoutEffect(() => {
    fitMetrics(stripRef.current);
  });
  useEffect(
    () =>
      observeElementResize(stripRef.current?.parentElement ?? null, () =>
        fitMetrics(stripRef.current),
      ),
    [stripRef],
  );
}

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
  const stripRef = useRef<HTMLDivElement>(null);
  useFitMetrics(stripRef);
  const rate = calcFinishedTokRate(turn);
  const ttft = calcTurnTiming(turn).ttft;
  const hasTtft = ttft.value !== null;
  const ttftText = formatTtft(ttft);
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
      ref={stripRef}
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
      />

      {rateText ? (
        <span
          className={`${styles.val} ${styles.speed}`}
          data-fit="speed"
          title={`速度 ${rateText}`}
        >
          {rateText}
        </span>
      ) : null}

      {hasTtft ? (
        <span
          className={`${styles.val} ${styles.ttft}`}
          data-fit="ttft"
          title={`首字时间 ${ttftText}`}
        >
          首字 {ttftText}
        </span>
      ) : null}

      {usage ? (
        <>
          <span
            className={`${styles.val} ${styles.inp}`}
            data-fit="input"
            title={`输入 ${tokens(inTok)}`}
          >
            <span className={styles.arrow} aria-hidden="true">
              ↑
            </span>
            {tokens(inTok)}
          </span>
          <span
            className={`${styles.val} ${styles.outp}`}
            data-fit="output"
            title={`输出 ${tokens(outTok)}`}
          >
            <span className={styles.arrow} aria-hidden="true">
              ↓
            </span>
            {tokens(outTok)}
          </span>
          {cacheText ? (
            <span
              className={`${styles.val} ${styles.cache}`}
              data-fit="cache"
              title={`缓存：${cacheText}`}
            >
              {cacheHitLabel ?? cacheText}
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
          aria-label={`逐次推理明细：${inferences.total} 步`}
          onClick={props.onToggleSteps}
        >
          <span>{inferences.total} 步</span>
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
        <span>逐次推理 · {inferences.total}</span>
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
