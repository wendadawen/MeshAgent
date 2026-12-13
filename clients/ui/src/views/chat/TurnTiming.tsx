// 单轮性能触发器与极简详情面板：展示模型、完成时间、TTFT、TPS、令牌与原生逐次推理表。

import { Icon } from "../../components/Icon";
import { clock, compactDuration, formatTokRate, fullTime, tokens } from "../../state/format";
import { calcFinishedTokRate } from "../../state/timelineHelpers";
import {
  MAX_TURN_INFERENCES,
  calcTurnInferences,
  calcTurnTiming,
  formatStreamMs,
  formatTtft,
  type InferenceStepMetrics,
} from "../../state/timing";
import type { TurnEntry } from "../../state/types";
import styles from "./TurnTiming.module.css";

function cacheSummary(read: number, write: number): string | null {
  if (read > 0 && write > 0) return `读 ${tokens(read)} · 写 ${tokens(write)}`;
  if (read > 0) return tokens(read);
  if (write > 0) return `写 ${tokens(write)}`;
  return null;
}

function stepCacheMeta(step: InferenceStepMetrics): string | null {
  const read = step.cacheReadTokens;
  const write = step.cacheCreationTokens;
  if (read > 0 && write > 0) return `缓 ${tokens(read)} · 写 ${tokens(write)}`;
  if (read > 0) return `缓 ${tokens(read)}`;
  if (write > 0) return `写 ${tokens(write)}`;
  return null;
}

export function TurnTimingTrigger(props: {
  summary: string;
  open: boolean;
  tone?: "default" | "error";
  title?: string;
  onToggle: () => void;
}) {
  const cls = [
    styles.trigger,
    props.open ? styles.triggerOpen : "",
    props.tone === "error" ? styles.triggerErr : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <button
      type="button"
      className={cls}
      title={props.title}
      aria-expanded={props.open}
      aria-label={`性能详情：${props.summary}`}
      onClick={props.onToggle}
    >
      {props.tone === "error" ? <Icon name="alert" size={12} /> : null}
      <span className={styles.triggerText}>{props.summary}</span>
      <Icon name={props.open ? "chevD" : "chevR"} size={11} className={styles.triggerChev} />
    </button>
  );
}

export function TurnTiming(props: { turn: TurnEntry; modelLabel?: string | null }) {
  const { turn } = props;
  const { ttft } = calcTurnTiming(turn);
  const ttftText = ttft.value !== null ? formatTtft(ttft) : "—";
  const rate = calcFinishedTokRate(turn);
  const tpsText = rate ? formatTokRate(rate.rate, rate.estimated) : "—";
  const inferences = calcTurnInferences(turn);
  const usage = turn.usage;
  const cacheText = usage
    ? cacheSummary(usage.cache_read_tokens, usage.cache_creation_tokens)
    : null;
  const modelDisplay = props.modelLabel || turn.model;

  return (
    <div className={styles.detail} role="region" aria-label="本轮性能详情">
      <dl className={styles.metrics}>
        {modelDisplay ? (
          <div className={styles.metric}>
            <dt>模型</dt>
            <dd title={turn.model ?? undefined}>{modelDisplay}</dd>
          </div>
        ) : null}
        {turn.finishedAt !== null ? (
          <div className={styles.metric}>
            <dt>完成于</dt>
            <dd title={fullTime(turn.finishedAt)}>{clock(turn.finishedAt)}</dd>
          </div>
        ) : null}
        <div className={styles.metric}>
          <dt>TTFT</dt>
          <dd>{ttftText}</dd>
        </div>
        <div className={styles.metric}>
          <dt>TPS</dt>
          <dd>{tpsText}</dd>
        </div>
        {turn.waitMs > 1000 ? (
          <div className={styles.metric}>
            <dt>等待</dt>
            <dd>{compactDuration(turn.waitMs)}</dd>
          </div>
        ) : null}
        {usage ? (
          <>
            <div className={styles.metric}>
              <dt>输入</dt>
              <dd>{tokens(usage.input_tokens)}</dd>
            </div>
            <div className={styles.metric}>
              <dt>输出</dt>
              <dd>{tokens(usage.output_tokens)}</dd>
            </div>
            {cacheText ? (
              <div className={styles.metric}>
                <dt>缓存</dt>
                <dd>{cacheText}</dd>
              </div>
            ) : null}
          </>
        ) : null}
      </dl>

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
                  const cacheMeta = stepCacheMeta(step);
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
                        {step.tps !== null ? formatTokRate(step.tps, true) : "—"}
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
}
