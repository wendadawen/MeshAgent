// 单轮耗时摘要与就近折叠口径：展示 TTFT、TPOT、既有 TPS 及原生上报的逐次推理明细。

import { useState } from "react";
import { Icon } from "../../components/Icon";
import { formatTokRate, tokens } from "../../state/format";
import { calcFinishedTokRate } from "../../state/timelineHelpers";
import {
  MAX_TURN_INFERENCES,
  calcTurnInferences,
  calcTurnTiming,
  formatInferenceInput,
  formatStreamMs,
  formatTpot,
  formatTtft,
} from "../../state/timing";
import type { TurnEntry } from "../../state/types";
import styles from "./TurnTiming.module.css";

export function TurnTiming(props: { turn: TurnEntry }) {
  const { turn } = props;
  const [open, setOpen] = useState(false);
  const { ttft, tpot } = calcTurnTiming(turn);
  const ttftText = formatTtft(ttft);
  const tpotText = formatTpot(tpot);
  const rate = calcFinishedTokRate(turn);
  const tpsText = rate ? formatTokRate(rate.rate, rate.estimated) : "未知";
  const inferences = open ? calcTurnInferences(turn) : null;

  return (
    <>
      <button
        type="button"
        className={`${styles.trigger} ${open ? styles.triggerOpen : ""}`}
        aria-expanded={open}
        aria-label={`性能明细：TTFT ${ttftText}，TPOT ${tpotText}`}
        onClick={() => setOpen((v) => !v)}
      >
        <span>
          TTFT {ttftText} · TPOT {tpotText}
        </span>
        <Icon name={open ? "chevD" : "chevR"} size={11} />
      </button>
      {open && inferences ? (
        <div className={styles.detail} role="region" aria-label="本轮性能详情">
          <div>
            TTFT <span className={styles.val}>{ttftText}</span>（{ttft.note}）· TPOT{" "}
            <span className={styles.val}>{tpotText}</span>（{tpot.note}）· TPS{" "}
            <span className={styles.val}>{tpsText}</span>
          </div>
          {inferences.steps.length > 0 ? (
            <>
              <div className={styles.stepsHead}>
                <span>逐次推理（原生实测 {inferences.steps.length} 步）</span>
                {inferences.capped ? (
                  <span className={styles.cap}>仅展示前 {MAX_TURN_INFERENCES} 步</span>
                ) : null}
              </div>
              <ol className={styles.steps} aria-label="逐次推理明细">
                {inferences.steps.map((step) => {
                  const stepTpot = formatTpot(step.tpot);
                  const stepTps = step.tps !== null ? formatTokRate(step.tps, true) : "未知";
                  return (
                    <li key={step.index} className={styles.step}>
                      <div className={styles.stepTop}>
                        <span className={styles.stepIdx}>#{step.index}</span>
                        <span className={styles.stepModel} title={step.model ?? undefined}>
                          {step.model ?? "未知模型"}
                        </span>
                      </div>
                      <div className={styles.stepMeta}>
                        <span>
                          输入(实测){" "}
                          <span className={styles.val}>{formatInferenceInput(step)}</span>
                        </span>
                        <span>
                          输出(实测) <span className={styles.val}>{tokens(step.outputTokens)}</span>
                        </span>
                        <span>
                          {step.streamMs !== null ? "流式耗时(观测)" : "流式耗时"}{" "}
                          <span className={styles.val}>{formatStreamMs(step.streamMs)}</span>
                        </span>
                        <span>
                          TTFT <span className={styles.val}>未知</span>
                        </span>
                        <span title={step.tpot.note}>
                          {step.tpot.value !== null ? "TPOT(估算)" : "TPOT"}{" "}
                          <span className={styles.val}>{stepTpot}</span>
                        </span>
                        <span title={step.tpot.note}>
                          {step.tps !== null ? "TPS(估算)" : "TPS"}{" "}
                          <span className={styles.val}>{stepTps}</span>
                        </span>
                      </div>
                    </li>
                  );
                })}
              </ol>
              <div className={styles.scope}>
                令牌为原生实测（缓存含于输入），流式耗时为驱动观测；单次 TTFT 恒未知，TPOT/TPS
                仅在流式耗时≥300ms 且输出≥2 tok
                时按观测推算（估算，非服务端实测）。未闭合步或原生子代理不计入，逐次之和可能小于整轮汇总。
              </div>
            </>
          ) : (
            <div className={styles.scope}>
              事件流观测口径，非服务端实测；未上报逐次推理边界，不按思考切换或工具间隔拆分独立请求。
            </div>
          )}
        </div>
      ) : null}
    </>
  );
}
